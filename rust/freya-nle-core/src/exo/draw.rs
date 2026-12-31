//! Bounded Lua 5.1 evaluation of ExEdit custom-object scripts.
//!
//! A custom object (`カスタムオブジェクト` / 自定义物件) is a Lua program that builds its
//! picture through the `obj` table: it reads trackbar and checkbox values, loads a figure
//! or a line of text with `obj.load`, mutates `obj.ox`/`obj.rz`/`obj.zoom`/`obj.alpha`,
//! and emits draws with `obj.draw`. This module runs such a script once, for one frame,
//! and returns the draw list it produced instead of drawing anything itself.
//!
//! An animation stack shares Lua globals and modules within an object frame.
//! Standalone evaluations use a fresh VM. Every call gets
//! fresh object state and an instruction allowance drawn from the batch budget.
//! `require` is restricted to the script's own directory and the package's script root
//! (two roots in ExEdit's own `package.path` template).
//! Only `pcall(require, name)` lookup probes are available: a script cannot catch budget
//! exhaustion or compile arbitrary source. `io.open` always returns permission denied,
//! so optional files can be skipped without exposing file handles, directory contents or
//! writable host paths.
//!
//! Fidelity notes, kept honest rather than silent:
//!
//! - `obj.load("text", …)` reports the size of the renderer's text texture when the host
//!   supplies a [`ScriptTextMeasure`]: the font stack, visible speed/time prefix, spacing,
//!   outline, shadow and padding are measured without allocating pixels. The measurement
//!   follows Freya's text layout rather than Windows GDI rounding, so values can differ by
//!   a pixel from ExEdit. Vertical text (`align >= 9`) is unsupported by that renderer.
//!   Plan-only hosts without a measurer still read `obj.w`/`obj.h` as 0. Figure loads
//!   report the size ExEdit's figure dialog uses (`size` is the drawn half-extent, so a
//!   figure of size 100 covers 200 px).
//! - `obj.rand` uses the classic mixer. Nonnegative seeds use Freya clip identity,
//!   so their sequences can differ from the original project's.
//! - Single-pixel reads and writes independently target the object or screen.
//!   One current-image raster and ordered screen snapshots come from the
//!   rasterizer, never the planning VM. Bulk views always use the object.
//!
//! The obj field set and units come from ExEdit's Lua reference (`lua.txt`): rotations
//! are degrees where 360 is one turn, `obj.alpha` is 0.0–1.0, `obj.aspect` is -1.0–1.0
//! with positive squeezing horizontally, and `obj.frame`/`obj.time` are object-relative.

use super::encoding::TextEncoding;
use super::globals::lua_number;
use super::motion::{charge_source, install_module_loader, module_reader};
use super::{ScriptFilter, filter::script_filter_mapping};
use luna_core::runtime::heap::GcHeader;
use luna_core::runtime::{Gc, Table, Value};
use luna_core::version::LuaVersion;
use luna_core::vm::{LuaError, LuaUserdata, MetaMethod, UserdataMethods, Vm};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

mod audio;
mod frame;
mod movie;
mod pixel;
mod vibration;
pub use audio::ScriptAudio;
pub use movie::ScriptMovie;
pub use pixel::{Pixel, Yc};

const MEMORY_CAP: usize = 16 * 1024 * 1024;
/// Largest Lua body one evaluation accepts. The importer applies the same limit
/// before it decides a script can run, so an oversized body is preserved as a
/// placeholder instead of failing every frame.
pub const MAX_SCRIPT_BODY_BYTES: usize = 256 * 1024;
/// Keep ordinary raster work bounded. Procedural presets stamp thousands of
/// figures per frame (a dense procedural preset: eight curves across the screen
/// width, one figure each), so the cap sits above what one frame legitimately
/// draws. Classic has no per-frame draw cap, and the raster allowance is what
/// stops a loop that would never finish.
const MAX_DRAWS: i64 = 16_384;
const MAX_SPRITE_DRAWS: i64 = MAX_DRAWS;
/// Effect invocations one script may record.
const MAX_EFFECTS: i64 = 1024;
/// Native strings retained by one output, independently of the VM heap.
const MAX_OUTPUT_STRING_BYTES: usize = 8 * 1024 * 1024;
/// Extra `obj.setoption` pairs recorded for one evaluation.
const MAX_OPTIONS: i64 = 64;
/// Cumulative host-side pixel copies per VM. Lua's heap budget does
/// not account for native byte vectors, including copy-on-write snapshots.
const MAX_PIXEL_BYTES: usize = MAX_SCRIPT_DIMENSION as usize * MAX_SCRIPT_DIMENSION as usize * 4;
pub const MAX_SCRIPT_DIMENSION: i64 = 8192;
/// Buffer transfers one evaluation may sequence. Matches the draw cap: a transfer
/// rides between draws, so exceeding it is a runaway, not a big scene.
const MAX_BUFFER_OPS: i64 = MAX_DRAWS;
/// Instruction allowance for one frame of one script. A typical script spends thousands;
/// this leaves room for loops that place hundreds of draws while still bounding a stuck
/// script to a bounded slice of the caller's frame budget.
const DEFAULT_INSTRUCTION_BUDGET: i64 = 2_000_000;
// Procedural pixel loops can spend hundreds of instructions per pixel. Only
// raster retries may draw on this larger limit, never timeline evaluation.
const RASTER_INSTRUCTION_BUDGET: i64 = 8_000_000;
/// Marker asking the caller to rasterize the object image and retry with pixel data.
const PIXEL_REQUEST_MARKER: &str = "needs-pixels";
const FRAME_REQUEST_MARKER: &str = "needs-frame-pixels";
const MEDIA_REQUEST_MARKER: &str = "needs-local-media";
const UNSUPPORTED_MARKER: &str = "unsupported:";

/// Instruction budget shared by every script evaluated in one batch, so a scene of
/// script objects cannot each spend the full per-script allowance.
#[derive(Debug)]
pub struct ScriptDrawBudget {
    instructions: Cell<i64>,
    image_decoder: Option<ImageDecoder>,
    text_measure: Option<TextMeasure>,
    audio: std::cell::OnceCell<audio::Block>,
    audio_files: Option<audio::Files>,
    movies: Option<movie::Files>,
}

impl Default for ScriptDrawBudget {
    fn default() -> Self {
        Self::new(DEFAULT_INSTRUCTION_BUDGET)
    }
}

impl ScriptDrawBudget {
    /// A single worker's layer including the initial probe and its pixel retry.
    pub fn for_raster() -> Self {
        Self::new(RASTER_INSTRUCTION_BUDGET)
    }

    /// One batch's total instruction allowance.
    pub fn new(instructions: i64) -> Self {
        Self {
            instructions: Cell::new(instructions),
            image_decoder: None,
            text_measure: None,
            audio: Default::default(),
            audio_files: None,
            movies: None,
        }
    }

    /// Supply the mix once for this frame, including any object and screen retries.
    pub fn supply_audio(&self, audio: Arc<ScriptAudio>) -> bool {
        self.audio.set(audio::Block::new(audio)).is_ok()
    }

    /// Decode external files on the raster worker, at object-relative time.
    pub fn with_audio_decoder(
        mut self,
        decoder: fn(&Path, i32, f64) -> Option<ScriptAudio>,
    ) -> Self {
        self.audio_files = Some(audio::Files::new(decoder));
        self
    }

    /// Supply frames for `obj.load("movie", …)` from the raster worker.
    pub fn with_movie_decoder(
        mut self,
        decoder: fn(&Path, f64, bool) -> Option<ScriptMovie>,
    ) -> Self {
        self.movies = Some(movie::Files::new(decoder));
        self
    }

    /// Let the preview supply its media decoder. Plan-only evaluation can
    /// still resolve paths without depending on the media crate.
    pub fn with_image_decoder(mut self, decoder: fn(&Path) -> Option<ScriptPixels>) -> Self {
        self.image_decoder = Some(ImageDecoder(decoder));
        self
    }

    /// Measure `obj.load("text", …)` with the renderer's font stack. A missing
    /// measurer or an unsupported measurement leaves `obj.w`/`obj.h` at zero.
    pub fn with_text_measure(mut self, measure: Rc<dyn ScriptTextMeasure>) -> Self {
        self.text_measure = Some(TextMeasure(measure));
        self
    }

    fn remaining(&self) -> i64 {
        self.instructions.get()
    }

    fn charge(&self, spent: i64) {
        self.instructions.set(self.remaining() - spent.max(0));
    }
}

/// Measures the text texture a `ScriptResource::Text` draws. The host owns the
/// font stack; the core runtime only passes the current font and text settings.
pub trait ScriptTextMeasure {
    /// Returns `(width, height)` for the visible text at `speed`/`time`, or `None`
    /// when the font stack cannot measure it.
    fn measure(
        &self,
        font: &ScriptFont,
        text: &str,
        speed: f64,
        time: f64,
        align: i64,
    ) -> Option<(i64, i64)>;
}

struct TextMeasure(Rc<dyn ScriptTextMeasure>);

impl Clone for TextMeasure {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl std::fmt::Debug for TextMeasure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TextMeasure")
    }
}

impl LuaUserdata for TextMeasure {}

/// Why a custom-object script could not be evaluated.
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptDrawError {
    /// The instruction budget ran out.
    Budget,
    /// The script or its context is invalid or oversized.
    InvalidInput,
    /// The script called an API this runtime does not carry; the message names it.
    Unsupported(String),
    /// The script needs the current object or a composited frame. `frm` requests
    /// are independent of the one object raster in [`ScriptDrawContext::pixels`].
    NeedsPixels {
        resource: Option<ScriptResource>,
        font: Box<ScriptFont>,
        /// Present for a buffer or screen read. The caller rebuilds it from
        /// these ordered operations instead of rasterizing a single resource.
        buffer: Option<Box<ScriptBufferRequest>>,
    },
    /// The script asked for timeline audio before the host supplied a mix block.
    NeedsAudio,
    /// Plan-only evaluation encountered a file requiring a media decoder.
    NeedsMedia,
    /// The script raised a Lua error; the message is the error text.
    Runtime(String),
}

impl std::fmt::Display for ScriptDrawError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Budget => formatter.write_str("script evaluation exceeded its work budget"),
            Self::InvalidInput => formatter.write_str("invalid or oversized script input"),
            Self::Unsupported(api) => write!(formatter, "{api} is not supported yet"),
            Self::NeedsPixels {
                buffer: Some(b), ..
            } if b.name.as_ref() == "frm" => {
                formatter.write_str("the script needs the composited frame's pixels")
            }
            Self::NeedsPixels { .. } => {
                formatter.write_str("the script needs the object's pixel data")
            }
            Self::NeedsAudio => formatter.write_str("the script needs the timeline audio"),
            Self::NeedsMedia => formatter.write_str("the script needs a local media decoder"),
            Self::Runtime(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ScriptDrawError {}

/// The object's own standard-drawing outputs, the values `obj.getvalue` reads. The
/// zoom keeps `obj.getvalue`'s documented unit (100 is unscaled), which differs from
/// `obj.zoom`'s 1.0.
///
/// The `curve` carries the animated fields' keyframes so the time form
/// `obj.getvalue("x", t)` samples the same interpolation the picture uses; a field
/// that never animates reads its constant.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScriptBaseValues {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub rx: f64,
    pub ry: f64,
    pub rz: f64,
    pub cx: f64,
    pub cy: f64,
    pub cz: f64,
    /// 100 is unscaled.
    pub zoom: f64,
    /// -1.0..=1.0.
    pub aspect: f64,
    /// 0.0..=1.0.
    pub alpha: f64,
    /// Curves keyed by base field or by filter-local `track.trackN`.
    pub curve: Arc<BTreeMap<String, ScriptCurve>>,
}

/// One animated field's keyframes, kept in document frames with the interpolation
/// each segment stores, so a timed `obj.getvalue` samples what the picture shows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScriptCurve {
    pub fps: f64,
    pub points: Arc<[serde_json::Value]>,
    pub(crate) expression: Option<crate::bake_plan::TimedExpression>,
    /// Seconds added before sampling. Inherited group-control trackbars use the
    /// control's clock while `obj.time` stays object-relative, so their curve
    /// queries need `(target start - source start) / fps` here.
    pub(crate) time_offset: f64,
}

impl ScriptCurve {
    /// Expression source participates in preview cache identity alongside the track.
    pub fn expression_source(&self) -> Option<&str> {
        self.expression.as_ref()?.source()
    }

    fn frame_at(&self, time_seconds: f64) -> Option<i32> {
        use crate::keyframe_document::point_frame;
        if !time_seconds.is_finite()
            || !self.time_offset.is_finite()
            || !self.fps.is_finite()
            || self.fps <= 0.0
        {
            return None;
        }
        // A held keyframe stops changing the input, not the expression clock.
        let (first, last) = if let Some(expression) = &self.expression {
            (0, expression.last_frame())
        } else {
            (
                point_frame(self.points.first()?),
                point_frame(self.points.last()?),
            )
        };
        // The timed query starts from the target's clock; an inherited filter's
        // trackbars live on the control's clock, so shift before converting.
        let seconds = time_seconds + self.time_offset;
        // Even finite seconds may overflow when scaled by the frame rate.
        Some(
            (seconds * self.fps)
                .round()
                .max(f64::from(first))
                .min(f64::from(last)) as i32,
        )
    }

    fn sample_frame(&self, name: &str, frame: i32, remaining: &Cell<i64>) -> Option<f64> {
        use crate::bake_plan::MAX_EVALUATED_VALUE;
        let value = if let Some(expression) = &self.expression {
            let value = expression.sample(frame, remaining);
            if remaining.get() <= 0 {
                return None;
            }
            value
        } else {
            let sampled = crate::keyframe_document::evaluate_resolved_track(
                &self.points,
                frame,
                &serde_json::Value::Null,
            );
            crate::bake_plan::numeric_value(&sampled).or_else(|| sampled.as_str()?.parse().ok())?
        };
        let limit = if name == "aspect" {
            1.0
        } else {
            MAX_EVALUATED_VALUE
        };
        Some(value.clamp(-limit, limit))
    }
}

impl ScriptBaseValues {
    /// The value at a time in seconds, sampled with the keyframes' own interpolation
    /// and clamped at the ends. A field without a curve is its constant.
    pub fn value_at(&self, name: &str, time_seconds: f64) -> Option<f64> {
        let Some(curve) = self.curve.get(name) else {
            return self.constant(name);
        };
        curve.sample_frame(
            name,
            curve.frame_at(time_seconds)?,
            &Cell::new(DEFAULT_INSTRUCTION_BUDGET),
        )
    }

    /// The unanimated value of a base field.
    pub fn constant(&self, name: &str) -> Option<f64> {
        match name {
            "x" => Some(self.x),
            "y" => Some(self.y),
            "z" => Some(self.z),
            "rx" => Some(self.rx),
            "ry" => Some(self.ry),
            "rz" => Some(self.rz),
            "cx" => Some(self.cx),
            "cy" => Some(self.cy),
            "cz" => Some(self.cz),
            "zoom" => Some(self.zoom),
            "aspect" => Some(self.aspect),
            "alpha" => Some(self.alpha),
            _ => None,
        }
    }
}

/// The current image's pixels, as the pixel APIs read them: straight RGBA, one row
/// per stride, with the size `getpixel()` reports.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptPixels {
    pub width: i64,
    pub height: i64,
    pub rgba: Vec<u8>,
}

impl ScriptPixels {
    /// A filter can remove the entire object. This is distinct from having
    /// no decoded image yet, and must not trigger another raster request.
    pub fn empty() -> Self {
        Self {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.width == 0 && self.height == 0 && self.rgba.is_empty()
    }

    fn valid(&self) -> bool {
        (1..=MAX_SCRIPT_DIMENSION).contains(&self.width)
            && (1..=MAX_SCRIPT_DIMENSION).contains(&self.height)
            && self.rgba.len() == (self.width * self.height * 4) as usize
    }
}

#[derive(Debug, Clone, Copy)]
struct ImageDecoder(fn(&Path) -> Option<ScriptPixels>);
impl LuaUserdata for ImageDecoder {}

/// The scene camera at this frame, as `obj.getoption("camera_param")` reports it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptCamera {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub tx: f64,
    pub ty: f64,
    pub tz: f64,
    pub roll: f64,
    pub fov: f64,
}

impl LuaUserdata for ScriptCamera {}

impl ScriptCamera {
    /// Each call returns a fresh table. Editing the snapshot is not a camera
    /// update, even if the next query comes from the same script.
    fn snapshot(vm: &mut Vm, camera: Option<Self>, height: f64) -> Value {
        let Some(camera) = camera else {
            // The no-camera branch of classic getoption returns d directly
            // in fixed-point units, unlike the active camera's scaled d.
            return Value::Table(
                vm.new_table()
                    .with("x", Value::Int(0))
                    .with("y", Value::Int(0))
                    .with("z", Value::Int(-1024))
                    .with("d", Value::Int(0x400000))
                    .with("tx", Value::Int(0))
                    .with("ty", Value::Int(0))
                    .with("tz", Value::Int(0))
                    .with("rz", Value::Int(0))
                    .with("ux", Value::Int(0))
                    .with("uy", Value::Int(-1))
                    .with("uz", Value::Int(0))
                    .build(),
            );
        };
        let [ux, uy, uz] = camera.up();
        let distance = height * 0.5 / (camera.fov.clamp(0.01, 179.99).to_radians() * 0.5).tan();
        Value::Table(
            vm.new_table()
                .with("rz", Value::Float(camera.roll))
                .with("ux", Value::Float(ux))
                .with("uy", Value::Float(uy))
                .with("uz", Value::Float(uz))
                .with("d", Value::Float(distance))
                .with("x", Value::Float(camera.x))
                .with("y", Value::Float(camera.y))
                .with("z", Value::Float(camera.z))
                .with("tx", Value::Float(camera.tx))
                .with("ty", Value::Float(camera.ty))
                .with("tz", Value::Float(camera.tz))
                .with("roll", Value::Float(camera.roll))
                .with("fov", Value::Float(camera.fov))
                .build(),
        )
    }

    // ExEdit screen coordinates have positive Y down. Rotate the unrolled
    // up vector around the viewing axis; choose a stable right axis at a pole.
    fn up(self) -> [f64; 3] {
        let (x, y, z) = (self.tx - self.x, self.ty - self.y, self.tz - self.z);
        let horizontal = x.hypot(z);
        let length = horizontal.hypot(y);
        let (rx, rz) = if horizontal > 0.0 {
            (-z / horizontal, x / horizontal)
        } else {
            (1.0, 0.0)
        };
        let (pitch, flat) = if length > 0.0 {
            (y / length, horizontal / length)
        } else {
            (0.0, 1.0)
        };
        let (sin, cos) = self.roll.to_radians().sin_cos();
        [
            rz * pitch * cos + rx * sin,
            -flat * cos,
            -rx * pitch * cos + rz * sin,
        ]
    }
}

/// Immutable object metadata shared by the scripts before any filters expand
/// to render passes. Enabled indices address the same list.
#[derive(Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct ScriptStack {
    pub names: Vec<String>,
    pub enabled: Vec<usize>,
    pub positions: Vec<usize>,
    /// Clip-relative section starts, excluding frame zero and the end sentinel.
    pub midpoints: Arc<[i32]>,
}

/// A standalone script has no neighbouring filters.
#[derive(Debug, Default, Clone, PartialEq, Hash)]
pub struct ScriptOptions {
    pub(crate) layers: Option<crate::bake_plan::ScriptLayers>,
    pub(crate) stack: Arc<ScriptStack>,
    pub(crate) effect_index: usize,
    /// Filter-local modes, without ExEdit's extra motion flags.
    pub(crate) track_modes: [u8; 4],
    /// The script runs as a filter object over the composition below.
    pub(crate) filter_object: bool,
}

impl LuaUserdata for ScriptOptions {}

impl ScriptOptions {
    fn neighbour(&self, offset: isize, skip: bool) -> Option<&str> {
        let position = *self.stack.positions.get(self.effect_index)?;
        let target = if skip {
            let active = self.stack.enabled.binary_search(&position).ok()?;
            *self.stack.enabled.get(active.checked_add_signed(offset)?)?
        } else {
            position.checked_add_signed(offset)?
        };
        self.stack.names.get(target).map(String::as_str)
    }
}

/// Inputs for one frame of one custom object.
#[derive(Debug)]
pub struct ScriptDrawContext<'a> {
    pub options: ScriptOptions,
    /// True for output frames, false in interactive preview.
    pub saving: bool,
    /// The scene camera covering this layer, if one is active.
    pub camera: Option<ScriptCamera>,
    /// The script entry's own identifier (`設定@uf_easing`), as `script_name` reads.
    pub script_name: String,
    /// The evaluated standard-drawing outputs, for `obj.getvalue`'s current-value form.
    pub base: Option<&'a ScriptBaseValues>,
    /// Search the selected script's directory first, then the package's script root.
    pub module_dir: Option<&'a Path>,
    pub module_root: Option<&'a Path>,
    /// Breaks ties between legacy code pages for non-UTF-8 modules.
    pub module_encoding: Option<TextEncoding>,
    /// Trackbar values in declaration order, keyed by Lua name (`track0` or a group's).
    pub tracks: &'a [(String, f64)],
    /// Checkbox values in declaration order, keyed by Lua name (`check0` or a group's).
    pub checks: &'a [(String, bool)],
    /// The `--param` block, verbatim.
    pub param: Option<&'a str>,
    /// The `--dialog` values as ExEdit stores them: `name=value;name=value`, with the
    /// entry's defaults already folded in by the importer. ExEdit sets each name as a
    /// global before the script runs, so the runtime does the same.
    pub dialog: Option<&'a str>,
    /// The current image's pixels on the retry pass: straight RGBA at the resource's
    /// size. None on the first pass, which is what makes the pixel APIs ask for it.
    pub pixels: Option<ScriptPixels>,
    /// Object-relative frame of the frame being rendered.
    pub frame: i32,
    /// Total frames the object covers.
    pub totalframe: i32,
    /// Frames per second of the owning scene.
    pub fps: f64,
    /// Scene size in pixels, as `obj.screen_w`/`obj.screen_h`.
    pub screen: (i32, i32),
    /// Timeline layer the object sits on, as `obj.layer`.
    pub layer: i32,
    /// Stable per-clip identifier seeding `obj.rand`.
    pub object_id: i64,
}

impl ScriptDrawContext<'_> {
    fn time(&self) -> f64 {
        f64::from(self.frame) / self.fps
    }

    fn totaltime(&self) -> f64 {
        f64::from(self.totalframe) / self.fps
    }
}

/// Transform state a script reads and writes, mirroring the `obj` fields of the same
/// names. `obj.draw` snapshots it; the output reports the final state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptTransform {
    pub ox: f64,
    pub oy: f64,
    pub oz: f64,
    pub cx: f64,
    pub cy: f64,
    pub cz: f64,
    pub rx: f64,
    pub ry: f64,
    pub rz: f64,
    /// 1.0 is unscaled, the unit ExEdit's `obj.zoom` uses.
    pub zoom: f64,
    /// -1.0..=1.0; positive squeezes horizontally, negative vertically.
    pub aspect: f64,
    /// 0.0..=1.0.
    pub alpha: f64,
}

impl Default for ScriptTransform {
    /// ExEdit's documented defaults: unscaled and fully opaque, everything else zero.
    fn default() -> Self {
        Self {
            ox: 0.0,
            oy: 0.0,
            oz: 0.0,
            cx: 0.0,
            cy: 0.0,
            cz: 0.0,
            rx: 0.0,
            ry: 0.0,
            rz: 0.0,
            zoom: 1.0,
            aspect: 0.0,
            alpha: 1.0,
        }
    }
}

impl ScriptTransform {
    fn read(vm: &mut Vm, table: Gc<Table>) -> Self {
        let read = |vm: &mut Vm, name: &str| -> f64 {
            match field(vm, table, name) {
                Value::Int(value) => value as f64,
                Value::Float(value) => value,
                _ => 0.0,
            }
        };
        Self {
            ox: read(vm, "ox"),
            oy: read(vm, "oy"),
            oz: read(vm, "oz"),
            cx: read(vm, "cx"),
            cy: read(vm, "cy"),
            cz: read(vm, "cz"),
            rx: read(vm, "rx"),
            ry: read(vm, "ry"),
            rz: read(vm, "rz"),
            zoom: read(vm, "zoom"),
            aspect: read(vm, "aspect"),
            alpha: read(vm, "alpha"),
        }
    }
}

/// Font state for `obj.load("text", …)` as left by the most recent `obj.setfont`.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptFont {
    /// Empty selects the environment's default font, as in ExEdit.
    pub name: Arc<str>,
    pub size: f64,
    /// 0–6: plain, shadow, faint shadow, outline, thin outline, bold outline, square.
    pub deco: i64,
    /// Text colour, 0xRRGGBB.
    pub color: Option<i64>,
    /// Shadow or outline colour, 0xRRGGBB.
    pub outline_color: Option<i64>,
    pub bold: bool,
    pub italic: bool,
    pub char_spacing: f64,
    pub line_spacing: f64,
}

impl Default for ScriptFont {
    fn default() -> Self {
        Self {
            name: Arc::default(),
            size: 30.0,
            deco: 0,
            color: None,
            outline_color: None,
            bold: false,
            italic: false,
            char_spacing: 0.0,
            line_spacing: 0.0,
        }
    }
}

/// A resource loaded by `obj.load` and drawn by `obj.draw`.
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptResource {
    /// Figure type zero takes the scene dimensions even when the destination
    /// is a smaller temporary buffer. A nonzero line leaves a transparent inset.
    Background {
        width: u32,
        height: u32,
        color: i64,
        line: u32,
    },
    /// `obj.load("figure", name, color, size, line, round, aspect)`.
    Figure {
        /// Localized built-in figure name as written by the script.
        name: Arc<str>,
        /// 0xRRGGBB.
        color: Option<i64>,
        /// Drawn half-extent: a figure of size 100 covers 200 px.
        size: f64,
        /// Stroke width in pixels; 0 draws no stroke.
        line: f64,
        round: bool,
        /// -1.0..=1.0.
        aspect: f64,
    },
    /// `obj.load("text", text, speed, time, align)`. The string is shared: a frame
    /// that draws one long text many times must not copy it per draw.
    Text {
        text: Arc<str>,
        /// Characters per second; 0 shows the whole string.
        speed: f64,
        /// Elapsed seconds against `speed`.
        time: f64,
        /// ExEdit's alignment index; 9 and above are vertical writing.
        align: i64,
    },
    /// `obj.load("image", path)`, resolved against the script's directory when the
    /// script wrote a relative path.
    Image { path: Arc<str> },
    /// Immutable object image at the time of a draw or buffer copy.
    Pixels(Arc<ScriptPixels>),
    /// A buffer the script drew into or copied: `obj.load("tempbuffer")` or
    /// `obj.copybuffer("obj", …)`. The name is the canonical buffer key ("tmp" for
    /// the virtual buffer, "cache:…" for a named cache); the rasterizer owns the
    /// pixels and stamps whatever the buffer held at this point in the sequence.
    Buffer { name: Arc<str> },
}

/// Blend mode selected by `obj.setoption("blend", …)` for subsequent draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScriptBlend {
    #[default]
    Normal,
    Add,
    Subtract,
    Multiply,
    Screen,
    Overlay,
    Lighten,
    Darken,
    Luma,
    ColorDifference,
    /// Virtual-buffer-only alpha compositors from ExEdit's extended API.
    AlphaAdd,
    AlphaMax,
    AlphaSub,
    AlphaAdd2,
}

/// Where `obj.setoption("drawtarget", …)` asked a draw to land.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScriptDrawTarget {
    /// The frame being composed.
    #[default]
    Frame,
    /// The object's private virtual buffer.
    Temp,
}

/// One `obj.draw` call: what to draw and how.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptDraw {
    /// Number of layer effect calls already issued when this picture was drawn.
    pub after_effect: usize,
    pub transform: ScriptTransform,
    pub font: ScriptFont,
    pub resource: Option<ScriptResource>,
    /// The quad `obj.drawpoly` mapped the resource onto; `obj.draw` leaves it None and
    /// the resource draws whole under the transform.
    pub quad: Option<ScriptQuad>,
    pub blend: ScriptBlend,
    pub target: ScriptDrawTarget,
    /// Classic's `obj.setoption("antialias", 0)` turns edge smoothing off for
    /// the draws that follow it.
    pub antialias: bool,
    /// Classic's `obj.setoption("culling", 1)` drops back faces of a
    /// `obj.drawpoly` quad; a clockwise vertex order is the front face.
    pub culling: bool,
}

/// One `obj.drawpoly` call: a quad in object coordinates with optional texture
/// coordinates into the current resource.
///
/// The argument order is the one classic ExEdit reads: four (x, y, z)
/// triples, then eight texture coordinates, then a twelfth-bit transparency. The z
/// coordinates are recorded verbatim, because ExEdit keeps them all the way to
/// AviUtl's frame-buffer draw, which receives the object transform and the corners
/// and projects them there. Freya's raster
/// maps the quad by its x and y and only accepts faces at zero depth; the corners are
/// clockwise from vertex 0, the winding ExEdit documents as the front face.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptQuad {
    /// x, y, z for each of the four corners.
    pub points: [[f64; 3]; 4],
    /// u0, v0, u1, v1, u2, v2, u3, v3 in resource pixels; None maps the whole
    /// resource.
    pub uv: Option<[f64; 8]>,
}

/// One ordered buffer copy, including private snapshots for object destinations.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptBufferOp {
    /// Draws emitted before this transfer.
    pub after_draw: usize,
    pub transfer: ScriptBufferTransfer,
    /// The font a text resource captured, so the cached image rasterizes with the
    /// typeface the script had chosen when it copied.
    pub font: ScriptFont,
}

/// What a buffer transfer copies.
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptBufferTransfer {
    /// Explicit drawtarget dimensions reset the virtual canvas, even if unchanged.
    ClearTemp { width: u32, height: u32 },
    /// Consecutive direct writes to the screen, already blended. Entries are
    /// (row-major pixel index, opaque RGBA), not object-space draws.
    WriteFrame(Arc<[(u32, [u8; 4])]>),
    /// Snapshot the composited scene, including preceding frame draws but not
    /// later ones. Target the private object, `tmp`, or a `frm` pixel retry.
    CaptureFrame {
        destination: Arc<str>,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    /// Load an independent copy of a virtual canvas region into the object.
    LoadTempRegion {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    /// `copybuffer("tmp"/"cache:…", "obj")` and buffer-to-buffer copies: the named
    /// buffer takes this content. `None` clears it, as copying an object with no
    /// image does.
    BufferFromResource {
        destination: Arc<str>,
        resource: Option<ScriptResource>,
    },
    /// Draw into a transparent screen-sized object, not the composited frame.
    ProjectObject(ScriptTransform),
    /// Mutate the private object buffer once, between the surrounding draws.
    FilterObject(ScriptFilter),
}

impl LuaUserdata for ScriptFilter {}
impl LuaUserdata for ScriptBufferTransfer {}

/// Requests for the layer stack. Filters on loaded images live in `buffer_ops` instead.
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptEffectCall {
    /// `obj.effect()` with no arguments: continue with the object's own filter stack.
    ContinueStack,
    /// An animation's input layer has no CPU image at bake time.
    LayerFilter(ScriptFilter),
}

/// An option value kept as the script wrote it.
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptEffectValue {
    Number(f64),
    Str(Arc<str>),
    Bool(bool),
}

/// The operations that built a script buffer at the point of a pixel read.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptBufferRequest {
    /// Canonical buffer key: `frm`, `tmp`, `cache:…`, or a copy's own.
    pub name: Arc<str>,
    /// Draws emitted before the request, in order.
    pub draws: Vec<ScriptDraw>,
    /// Transfers sequenced among those draws.
    pub ops: Vec<ScriptBufferOp>,
}

/// What one evaluation produced.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScriptDrawOutput {
    /// The last draw was supplied by the host, not an explicit frame draw.
    pub implicit_draw: bool,
    /// Draws in emission order. ExEdit draws an object that called `obj.draw` at least
    /// once only through those calls, so this list is the whole picture.
    pub draws: Vec<ScriptDraw>,
    /// Effect invocations in call order.
    pub effects: Vec<ScriptEffectCall>,
    /// Extra `obj.setoption` pairs that drawing does not act on yet, recorded verbatim.
    pub options: Vec<(Arc<str>, ScriptEffectValue)>,
    /// Buffer transfers in emission order: `after_draw` counts the draws that came
    /// before the transfer, so the rasterizer applies it between the right draws.
    pub buffer_ops: Vec<ScriptBufferOp>,
    /// Final `obj` transform state, for callers that apply a script's mutations.
    pub transform: ScriptTransform,
}

/// Runs one frame of one custom-object script in an independent Lua state.
pub fn evaluate_script_draw(
    body: &str,
    context: &ScriptDrawContext<'_>,
    budget: &ScriptDrawBudget,
) -> Result<ScriptDrawOutput, ScriptDrawError> {
    evaluate(body, context, budget, Input::Custom)
}

/// Plan an animation before the clip's image dimensions are known. A script
/// that reads them requests the decoded object, just like a pixel read.
pub fn evaluate_script_animation(
    body: &str,
    context: &ScriptDrawContext<'_>,
    budget: &ScriptDrawBudget,
) -> Result<ScriptDrawOutput, ScriptDrawError> {
    evaluate(body, context, budget, Input::Animation(None))
}

/// Plan against the logical object size, excluding transparent raster padding.
/// An explicit (0, 0) represents an empty object, not an unmeasured one.
pub fn evaluate_script_animation_with_size(
    body: &str,
    context: &ScriptDrawContext<'_>,
    budget: &ScriptDrawBudget,
    size: (u32, u32),
) -> Result<ScriptDrawOutput, ScriptDrawError> {
    evaluate(body, context, budget, Input::Animation(Some(size)))
}

/// A bounded Lua environment for an ordered stack of animation effects on one
/// object at one frame. Classic ExEdit reuses one VM for the frame and clears only
/// the stack before each draw. Here we keep globals and
/// loaded modules within one planning stack, not across seeks or worker jobs.
/// Budget exhaustion and invalid input discard the environment. Pixel/audio
/// requests leave a partial state: the renderer retries in a fresh batch after
/// replaying only completed entries with their original inputs.
#[derive(Default)]
pub struct ScriptAnimationBatch {
    cached: Option<AnimationVm>,
}

struct AnimationVm {
    scope: AnimationScope,
    vm: Vm,
    dispatch: Gc<Table>,
}

#[derive(PartialEq, Eq)]
struct AnimationScope {
    object: i64,
    frame: i32,
    duration: i32,
}

impl ScriptAnimationBatch {
    pub fn evaluate(
        &mut self,
        body: &str,
        context: &ScriptDrawContext<'_>,
        budget: &ScriptDrawBudget,
        size: Option<(u32, u32)>,
    ) -> Result<ScriptDrawOutput, ScriptDrawError> {
        evaluate_inner(
            body,
            context,
            budget,
            Input::Animation(size),
            RasterInputs::default(),
            Some(self),
        )
    }

    pub fn evaluate_with_image(
        &mut self,
        body: &str,
        context: &ScriptDrawContext<'_>,
        budget: &ScriptDrawBudget,
        image: Arc<ScriptPixels>,
        retry: Option<Arc<ScriptPixels>>,
        frames: &[Arc<ScriptPixels>],
    ) -> Result<ScriptDrawOutput, ScriptDrawError> {
        evaluate_inner(
            body,
            context,
            budget,
            Input::Decoded(image),
            RasterInputs {
                object: retry,
                frames,
            },
            Some(self),
        )
    }
}

pub(crate) enum Input {
    Custom,
    Animation(Option<(u32, u32)>),
    Decoded(Arc<ScriptPixels>),
}

/// Retain retry rasters by reference. A screen read after an object read
/// must not recopy a full object on every pass through the VM.
#[derive(Default)]
pub(crate) struct RasterInputs<'a> {
    pub object: Option<Arc<ScriptPixels>>,
    pub frames: &'a [Arc<ScriptPixels>],
}

pub(crate) fn evaluate(
    body: &str,
    context: &ScriptDrawContext<'_>,
    budget: &ScriptDrawBudget,
    input: Input,
) -> Result<ScriptDrawOutput, ScriptDrawError> {
    evaluate_with_rasters(body, context, budget, input, RasterInputs::default())
}

pub(crate) fn evaluate_with_rasters(
    body: &str,
    context: &ScriptDrawContext<'_>,
    budget: &ScriptDrawBudget,
    input: Input,
    rasters: RasterInputs<'_>,
) -> Result<ScriptDrawOutput, ScriptDrawError> {
    evaluate_inner(body, context, budget, input, rasters, None)
}

fn evaluate_inner(
    body: &str,
    context: &ScriptDrawContext<'_>,
    budget: &ScriptDrawBudget,
    input: Input,
    rasters: RasterInputs<'_>,
    mut batch: Option<&mut ScriptAnimationBatch>,
) -> Result<ScriptDrawOutput, ScriptDrawError> {
    // Take ownership before validation: every early return discards the VM.
    let cached = batch.as_deref_mut().and_then(|b| b.cached.take());
    if matches!(&input, Input::Decoded(p) if !p.is_empty() && !p.valid())
        || rasters
            .object
            .as_ref()
            .is_some_and(|p| !p.is_empty() && !p.valid())
        || rasters.frames.iter().any(|p| {
            !p.valid() || (p.width, p.height) != (context.screen.0.into(), context.screen.1.into())
        })
        || context
            .pixels
            .as_ref()
            .is_some_and(|p| !p.is_empty() && !p.valid())
        || body.len() > MAX_SCRIPT_BODY_BYTES
        || !context.fps.is_finite()
        || context.fps <= 0.0
        || context.totalframe < 1
        || context.screen.0 < 1
        || context.screen.1 < 1
    {
        return Err(ScriptDrawError::InvalidInput);
    }
    let cap = if context.pixels.is_some()
        || rasters.object.is_some()
        || !rasters.frames.is_empty()
        || matches!(input, Input::Decoded(_))
    {
        RASTER_INSTRUCTION_BUDGET
    } else {
        DEFAULT_INSTRUCTION_BUDGET
    };
    let allowance = budget.remaining().min(cap);
    if allowance <= 0 {
        return Err(ScriptDrawError::Budget);
    }
    let scope = AnimationScope {
        object: context.object_id,
        frame: context.frame,
        duration: context.totalframe,
    };
    let (mut vm, dispatch) = match cached.filter(|cached| cached.scope == scope) {
        Some(cached) => {
            let mut vm = cached.vm;
            vm.set_instr_budget(Some(allowance));
            vm.set_memory_cap(Some(MEMORY_CAP));
            (vm, Some(cached.dispatch))
        }
        None => (new_frame_vm(allowance), None),
    };
    let (output, active) = match setup_entry(&mut vm, context, dispatch, batch.is_some()) {
        Ok(dispatch) => (
            run_frame(&mut vm, body, context, budget, input, rasters, dispatch),
            dispatch,
        ),
        Err(error) => (Err(runtime_error(&mut vm, &error)), None),
    };
    let left = vm.instr_budget_remaining().unwrap_or(0);
    budget.charge(allowance - left.max(0));
    if left <= 0 || vm.memory_used() > MEMORY_CAP {
        // A spent budget is the dominant fact: even a script that "finished" right at
        // the edge cannot be trusted to do so on the next frame.
        return Err(ScriptDrawError::Budget);
    }
    if let (Some(batch), Some(dispatch)) = (batch, active)
        && !matches!(
            output,
            Err(ScriptDrawError::InvalidInput | ScriptDrawError::Budget)
        )
    {
        batch.cached = Some(AnimationVm {
            scope,
            vm,
            dispatch,
        });
    }
    output
}

fn new_frame_vm(allowance: i64) -> Vm {
    let mut vm = Vm::sandbox(LuaVersion::Lua51)
        .open_base()
        .open_math()
        .open_string()
        .open_table()
        .with_instr_budget(allowance)
        .with_memory_cap(MEMORY_CAP)
        .build();
    vm.set_jit_enabled(false);
    vm.set_loader_input_budget(2 * MAX_SCRIPT_BODY_BYTES);
    vm
}

fn setup_entry(
    vm: &mut Vm,
    context: &ScriptDrawContext<'_>,
    dispatch: Option<Gc<Table>>,
    shared: bool,
) -> Result<Option<Gc<Table>>, LuaError> {
    // Module files are canonicalized before the containment check in the native
    // loader. Keep the roots canonical too: on macOS, for example, `temp_dir()`
    // commonly yields `/tmp` while canonical paths resolve below `/private/tmp`.
    let directories = [context.module_dir, context.module_root]
        .map(|directory| directory.and_then(|path| path.canonicalize().ok()));
    let [local, root] = directories.each_ref().map(Option::as_deref);
    let reader = module_reader(
        vm,
        [local, root.filter(|&root| Some(root) != local)],
        context.module_encoding,
    );
    if let Some(dispatch) = dispatch {
        let reset = field(vm, dispatch, "reset_modules");
        vm.call_value(reset, &[reader])?;
        return Ok(Some(dispatch));
    }
    super::globals::install(vm, context.frame, context.totalframe, Default::default())?;
    let reset = install_module_loader(vm, reader, true)?;
    Ok(shared.then(|| {
        let dispatch = vm.new_table().with("reset_modules", reset).build();
        vm.pin_host(Value::Table(dispatch));
        dispatch
    }))
}

fn run_frame(
    vm: &mut Vm,
    body: &str,
    context: &ScriptDrawContext<'_>,
    host: &ScriptDrawBudget,
    input: Input,
    rasters: RasterInputs<'_>,
    dispatch: Option<Gc<Table>>,
) -> Result<ScriptDrawOutput, ScriptDrawError> {
    let state = build_state_table(vm, !matches!(input, Input::Custom));
    // Stay rooted even if a script replaces the global obj table. Release all
    // call-local bindings before the next script can run.
    let root = vm.pin_host(Value::Table(state));
    let output = run_frame_inner(vm, body, context, host, input, rasters, (state, dispatch));
    let _ = vm.unpin(root);
    if let Some(dispatch) = dispatch {
        set_table_field(vm, dispatch, "active", Value::Nil)
            .map_err(|error| runtime_error(vm, &error))?;
        set_table_field(vm, dispatch, "dofile_state", Value::Nil)
            .map_err(|error| runtime_error(vm, &error))?;
    }
    output
}

fn run_frame_inner(
    vm: &mut Vm,
    body: &str,
    context: &ScriptDrawContext<'_>,
    host: &ScriptDrawBudget,
    input: Input,
    rasters: RasterInputs<'_>,
    (state, dispatch): (Gc<Table>, Option<Gc<Table>>),
) -> Result<ScriptDrawOutput, ScriptDrawError> {
    // getpixeldata views can escape into a module/global for the lifetime of
    // the batch. They must share one native allocation limit across entries.
    let limits = dispatch.unwrap_or(state);
    let copies = match field(vm, limits, "copy_budget") {
        value @ Value::Userdata(_) => value,
        _ => {
            let copies = vm.create_userdata(CopyBudget(Rc::new(Cell::new(MAX_PIXEL_BYTES))));
            set_table_field(vm, limits, "copy_budget", copies)
                .map_err(|e| runtime_error(vm, &e))?;
            copies
        }
    };
    if let Some(dispatch) = dispatch {
        set_table_field(vm, state, "copy_budget", copies).map_err(|e| runtime_error(vm, &e))?;
        set_table_field(vm, state, "limits", Value::Table(dispatch))
            .map_err(|e| runtime_error(vm, &e))?;
    }
    let pixels = vm.create_userdata(frame::FramePixels::new(
        context.screen,
        rasters.frames,
        CopyBudget::from_value(copies),
    ));
    set_table_field(vm, state, "frame_pixels", pixels).map_err(|e| runtime_error(vm, &e))?;
    if let Some(audio) = host.audio.get() {
        let value = vm.create_userdata(audio.clone());
        set_table_field(vm, state, "audio", value).map_err(|e| runtime_error(vm, &e))?;
    }
    if let Some(files) = &host.audio_files {
        let value = vm.create_userdata(files.clone());
        set_table_field(vm, state, "audio_files", value).map_err(|e| runtime_error(vm, &e))?;
    }
    if let Some(movies) = &host.movies {
        let value = vm.create_userdata(movies.clone());
        set_table_field(vm, state, "movie_files", value).map_err(|e| runtime_error(vm, &e))?;
    }
    if let Some(decoder) = host.image_decoder {
        let value = vm.create_userdata(decoder);
        set_table_field(vm, state, "decoder", value).map_err(|e| runtime_error(vm, &e))?;
    }
    if let Some(measure) = &host.text_measure {
        let value = vm.create_userdata(measure.clone());
        set_table_field(vm, state, "text_measure", value).map_err(|e| runtime_error(vm, &e))?;
    }
    for (name, directory) in [
        ("module_dir", context.module_dir),
        ("module_root", context.module_root),
    ] {
        if let Some(directory) = directory
            && let Some(text) = directory.to_str()
        {
            let value = Value::Str(vm.intern_str(text));
            set_table_field(vm, state, name, value).map_err(|error| runtime_error(vm, &error))?;
        }
    }
    let obj = build_obj_table(vm, context, state, rasters.object);
    set_table_field(vm, state, "obj", Value::Table(obj))
        .map_err(|error| runtime_error(vm, &error))?;
    let bounds = match &input {
        Input::Custom => Some((0, 0)),
        Input::Animation(size) => *size,
        Input::Decoded(image) => Some((image.width as u32, image.height as u32)),
    };
    if bounds.is_none_or(|(w, h)| w != 0 && h != 0) {
        set_table_field(vm, state, "has_input", Value::Bool(true))
            .map_err(|e| runtime_error(vm, &e))?;
    }
    if let Some((width, height)) = bounds {
        set_table_field(vm, obj, "w", Value::Int(width.into()))
            .map_err(|e| runtime_error(vm, &e))?;
        set_table_field(vm, obj, "h", Value::Int(height.into()))
            .map_err(|e| runtime_error(vm, &e))?;
    } else {
        // Trigger only on a real Lua read, including indexed accesses from a
        // helper module. A load or an explicit assignment supplies a raw field
        // and bypasses __index. Host-side planning uses raw reads throughout.
        let index = vm.native(|vm, function, arguments| {
            if let Value::Str(key) = vm.nat_arg(function, arguments, 1)
                && matches!(key.as_bytes(), b"w" | b"h")
            {
                return Err(host_error(vm, PIXEL_REQUEST_MARKER));
            }
            Ok(vm.nat_return(function, &[Value::Nil]))
        });
        let meta = vm
            .new_table()
            .with("__index", index)
            .with("__metatable", false)
            .build();
        // Install the host's metatable directly: a preceding entry might
        // have replaced the Lua `setmetatable` global.
        // SAFETY: the exclusive VM borrow prevents concurrent access and GC.
        unsafe { obj.as_mut() }.set_metatable(Some(meta));
        vm.heap.barrier_back(obj.as_ptr() as *mut GcHeader);
    }
    // The input object exists from instruction one. Keep the retry slot free
    // for reads after a filter, load, or buffer transfer.
    if let Input::Decoded(image) = input {
        let data = PixelData::shared(vm, state, image);
        let resource = pixel_resource(vm, data);
        set_table_field(vm, state, "resource", resource).map_err(|e| runtime_error(vm, &e))?;
    }
    vm.set_global("obj", Value::Table(obj))
        .map_err(|error| runtime_error(vm, &error))?;
    // ExEdit2 `--track@name:` and `--check@name:` expose the value as a bare global
    // (`vx`, `mask`) rather than only as `obj.trackN`; classic entries use only the
    // trackN/checkN names, so this changes nothing for them.
    for (name, value) in context.tracks {
        if !name.starts_with("track") {
            vm.set_global(name, Value::Float(*value))
                .map_err(|error| runtime_error(vm, &error))?;
        }
    }
    for (name, value) in context.checks {
        if !name.starts_with("check") {
            vm.set_global(name, Value::Bool(*value))
                .map_err(|error| runtime_error(vm, &error))?;
        }
    }
    // ExEdit registers every drawing API both on `obj` and as a bare global — lua.txt
    // documents "obj. can be omitted" for each one — and the corpus takes the offer:
    // load, draw, setoption, effect, copybuffer, and drawpoly all appear bare. The
    // globals share the host state with the prefixed forms.
    let bare = [
        "load",
        "draw",
        "setoption",
        "effect",
        "copybuffer",
        "drawpoly",
        "setfont",
        "getinfo",
        "getoption",
        "getvalue",
        "setanchor",
        "getpixel",
        "putpixel",
        "copypixel",
        "getpixeldata",
        "putpixeldata",
        "pixeloption",
        "getaudio",
        "rand",
    ];
    if let Some(dispatch) = dispatch {
        bind_object_api(
            vm,
            dispatch,
            obj,
            bare.into_iter().chain(STUBS).chain(["interpolation"]),
        )
        .map_err(|error| runtime_error(vm, &error))?;
    }
    for name in bare.into_iter().chain(STUBS) {
        let api = obj.get(Value::Str(vm.intern_str(name)));
        vm.set_global(name, api)
            .map_err(|error| runtime_error(vm, &error))?;
    }
    // `dofile` belongs to Lua's base library and ExEdit's own manual recommends
    // it for scripts larger than the entry-size limit. Both roots are rebound
    // per entry, so a shared animation VM sees the current script's directory.
    // A script that saves the function itself (`include = dofile`) must follow
    // the active entry too, so the shared VM keeps one native that reads the
    // entry it is called from instead of capturing the entry it was bound in.
    let code_page = context
        .module_encoding
        .and_then(TextEncoding::legacy_code_page)
        .map_or(Value::Nil, Value::Int);
    let dofile = match dispatch {
        Some(dispatch) => {
            set_table_field(vm, dispatch, "dofile_state", Value::Table(state))
                .map_err(|error| runtime_error(vm, &error))?;
            set_table_field(vm, dispatch, "dofile_code_page", code_page)
                .map_err(|error| runtime_error(vm, &error))?;
            vm.native_with(active_dofile, Box::new([Value::Table(dispatch)]))
        }
        None => vm.native_with(script_dofile, Box::new([Value::Table(state), code_page])),
    };
    vm.set_global("dofile", dofile)
        .map_err(|error| runtime_error(vm, &error))?;

    // The dialog block is Lua that ExEdit prepends to the script body — that is how
    // its `local` declarations reach the body (`--dialog:…,local P_VIEW=1;…` is how
    // checkbox defaults are written), and it reproduces every literal form, table
    // literals included. A block that is not valid Lua degrades to the typed parse
    // rather than failing the script.
    let source = match context.dialog.filter(|dialog| !dialog.is_empty()) {
        Some(dialog) => {
            charge_source(vm, dialog.len()).map_err(|error| runtime_error(vm, &error))?;
            if vm.load(dialog.as_bytes(), b"ExEdit dialog values").is_ok() {
                Some(format!("{dialog}\n{body}"))
            } else {
                set_dialog_globals(vm, dialog).map_err(|error| runtime_error(vm, &error))?;
                None
            }
        }
        None => None,
    };
    charge_source(vm, body.len()).map_err(|error| runtime_error(vm, &error))?;
    if let Err(error) = vm.eval_chunk(source.as_deref().unwrap_or(body), "ExEdit custom object") {
        if vm.error_text(&error) == audio::REQUEST
            && matches!(field(vm, state, "needs_audio"), Value::Bool(true))
        {
            return Err(ScriptDrawError::NeedsAudio);
        }
        if vm.error_text(&error) == MEDIA_REQUEST_MARKER
            && matches!(field(vm, state, "needs_media"), Value::Bool(true))
        {
            return Err(ScriptDrawError::NeedsMedia);
        }
        if vm.error_text(&error) == FRAME_REQUEST_MARKER {
            let mut prefix = collect_output(vm, state, obj, false)?;
            prefix.buffer_ops.push(ScriptBufferOp {
                after_draw: prefix.draws.len(),
                font: ScriptFont::default(),
                transfer: ScriptBufferTransfer::CaptureFrame {
                    destination: "frm".into(),
                    x: 0,
                    y: 0,
                    width: context.screen.0 as u32,
                    height: context.screen.1 as u32,
                },
            });
            return Err(ScriptDrawError::NeedsPixels {
                resource: None,
                font: Box::default(),
                buffer: Some(Box::new(ScriptBufferRequest {
                    name: "frm".into(),
                    draws: prefix.draws,
                    ops: prefix.buffer_ops,
                })),
            });
        }
        if vm.error_text(&error) == PIXEL_REQUEST_MARKER {
            let mut pool = OutputPool::default();
            let resource = match field(vm, state, "resource") {
                Value::Table(resource) => read_resource(vm, resource, &mut pool)?,
                _ => None,
            };
            let font = match field(vm, state, "font") {
                Value::Table(font) => read_font(vm, font, &mut pool)?,
                _ => ScriptFont::default(),
            };
            // A buffer's image only exists in the rasterizer, and it depends on every
            // draw and transfer before the read. Hand those over so the caller can
            // rebuild exactly the buffer the script is looking at.
            let buffer = match &resource {
                Some(ScriptResource::Buffer { name }) => {
                    let prefix = collect_output(vm, state, obj, false)?;
                    Some(Box::new(ScriptBufferRequest {
                        name: name.clone(),
                        draws: prefix.draws,
                        ops: prefix.buffer_ops,
                    }))
                }
                _ => None,
            };
            return Err(ScriptDrawError::NeedsPixels {
                resource,
                font: Box::new(font),
                buffer,
            });
        }
        return Err(runtime_error(vm, &error));
    }
    collect_output(vm, state, obj, true)
}

/// An alias captured by a Lua module should use the current object, not keep
/// the previous call's native drawing state alive. Only the host can replace
/// the dispatch slot; Lua receives functions that look it up by name.
fn bind_object_api(
    vm: &mut Vm,
    dispatch: Gc<Table>,
    obj: Gc<Table>,
    names: impl Iterator<Item = &'static str>,
) -> Result<(), LuaError> {
    let current = vm.new_table().build();
    set_table_field(vm, dispatch, "active", Value::Table(current))?;
    for name in names {
        let key = Value::Str(vm.intern_str(name));
        table_set(vm, current, key, obj.get(key))?;
        let proxy = vm.native_with(call_active_api, Box::new([Value::Table(dispatch), key]));
        table_set(vm, obj, key, proxy)?;
    }
    Ok(())
}

fn call_active_api(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let Value::Table(dispatch) = vm.nat_upval(function, 0) else {
        unreachable!("object dispatch")
    };
    let Value::Table(active) = field(vm, dispatch, "active") else {
        return Err(host_error(vm, "script object is not active"));
    };
    let api = active.get(vm.nat_upval(function, 1));
    let args: Vec<_> = (0..arguments)
        .map(|i| vm.nat_arg(function, arguments, i))
        .collect();
    let result = vm.call_value(api, &args)?;
    Ok(vm.nat_return(function, &result))
}

/// Host state the natives share: `resource`, `font`, `blend`, `drawtarget`, `draws`,
/// `effects`, `options`, and the `obj` table itself. Only the natives hold it.
fn build_state_table(vm: &mut Vm, animation: bool) -> Gc<Table> {
    let empty_name = Value::Str(vm.intern_str(""));
    let font = vm
        .new_table()
        .with("name", empty_name)
        .with("size", Value::Float(30.0))
        .with("deco", Value::Int(0))
        .with("color", Value::Nil)
        .with("outline", Value::Nil)
        .with("bold", Value::Bool(false))
        .with("italic", Value::Bool(false))
        .with("charspacing", Value::Float(0.0))
        .with("linespacing", Value::Float(0.0))
        .build();
    let blend = Value::Str(vm.intern_str("normal"));
    let drawtarget = Value::Str(vm.intern_str("frame"));
    let antialias = Value::Bool(true);
    let culling = Value::Bool(false);
    let draws = Value::Table(vm.new_table().build());
    let effects = Value::Table(vm.new_table().build());
    let options = Value::Table(vm.new_table().build());
    let buffer_ops = Value::Table(vm.new_table().build());
    vm.new_table()
        .with("resource", Value::Nil)
        .with("font", Value::Table(font))
        .with("blend", blend)
        .with("drawtarget", drawtarget)
        .with("antialias", antialias)
        .with("culling", culling)
        .with("draws", draws)
        .with("animation", Value::Bool(animation))
        .with("effects", effects)
        .with("options", options)
        .with("buffer_ops", buffer_ops)
        .build()
}

const STUBS: [&str; 6] = [
    "mes",
    "getfont",
    "multiobject",
    "setregion",
    "setcolor",
    "filter",
];

/// The `obj` table the script sees: context fields, mutable transform fields, and the
/// API functions. Writable fields start at ExEdit's documented defaults.
fn build_obj_table(
    vm: &mut Vm,
    context: &ScriptDrawContext<'_>,
    state: Gc<Table>,
    retry: Option<Arc<ScriptPixels>>,
) -> Gc<Table> {
    let state_arg = Value::Table(state);
    let load = vm.native_with(
        load,
        Box::new([
            state_arg,
            Value::Int(context.screen.0.into()),
            Value::Int(context.screen.1.into()),
            Value::Float(context.time()),
        ]),
    );
    let draw = vm.native_with(draw, Box::new([state_arg]));
    let effect = vm.native_with(
        effect,
        Box::new([
            state_arg,
            Value::Int(context.frame.into()),
            Value::Float(context.time()),
            Value::Int(context.screen.0.into()),
            Value::Int(context.screen.1.into()),
        ]),
    );
    let setoption = vm.native_with(setoption, Box::new([state_arg]));
    let setfont = vm.native_with(setfont, Box::new([state_arg]));
    let drawpoly = vm.native_with(drawpoly, Box::new([state_arg]));
    let copybuffer = vm.native_with(
        copybuffer,
        Box::new([
            state_arg,
            Value::Int(context.screen.0.into()),
            Value::Int(context.screen.1.into()),
        ]),
    );
    let setanchor = vm.native_with(setanchor, Box::new([state_arg]));
    let interpolation = vm.native(super::motion::interpolation);
    let getinfo = vm.native_with(
        getinfo,
        Box::new([
            state_arg,
            Value::Bool(context.saving),
            Value::Bool(context.options.filter_object),
        ]),
    );
    let rand = vm.native_with(
        rand,
        Box::new([
            Value::Int(context.object_id),
            Value::Int(context.frame.into()),
        ]),
    );
    let getaudio = vm.native_with(
        audio::getaudio,
        Box::new([
            state_arg,
            Value::Int(context.frame.into()),
            Value::Float(context.fps),
        ]),
    );

    // Collect every non-constant entry before the builder borrows the VM.
    let param = context.param.map(|param| Value::Str(vm.intern_str(param)));
    let script_name = Value::Str(vm.intern_str(&context.script_name));
    let entries = context
        .tracks
        .iter()
        .map(|(name, value)| (name.as_str(), Value::Float(*value)))
        .chain(
            context
                .checks
                .iter()
                .map(|(name, value)| (name.as_str(), Value::Bool(*value))),
        )
        .collect::<Vec<_>>();
    // Everything else in ExEdit's registered surface is present but fails the
    // evaluation when called, so a script that needs it falls back instead of
    // silently drawing with invented values.
    let stubs = STUBS.map(|name| {
        let stub_name = Value::Str(vm.intern_str(name));
        (name, vm.native_with(unsupported, Box::new([stub_name])))
    });

    let camera = context
        .camera
        .map_or(Value::Nil, |camera| vm.create_userdata(camera));
    let base_values = context
        .base
        .map(|base| {
            vm.new_table()
                .with("x", Value::Float(base.x))
                .with("y", Value::Float(base.y))
                .with("z", Value::Float(base.z))
                .with("rx", Value::Float(base.rx))
                .with("ry", Value::Float(base.ry))
                .with("rz", Value::Float(base.rz))
                .with("cx", Value::Float(base.cx))
                .with("cy", Value::Float(base.cy))
                .with("cz", Value::Float(base.cz))
                .with("zoom", Value::Float(base.zoom))
                .with("aspect", Value::Float(base.aspect))
                .with("alpha", Value::Float(base.alpha))
                .build()
        })
        .map_or(Value::Nil, Value::Table);
    let curve_table = build_curve_host(vm, context.base);
    let mut tracks = vm.new_table();
    for (name, value) in context.tracks {
        tracks = tracks.with(name.as_str(), Value::Float(*value));
    }
    let tracks = Value::Table(tracks.build());
    let end_time = f64::from(context.totalframe - 1) / context.fps;
    let options = vm.create_userdata(context.options.clone());
    let getvalue = vm.native_with(
        getvalue,
        Box::new([
            tracks,
            base_values,
            curve_table,
            Value::Float(context.time()),
            Value::Float(end_time),
            options,
            Value::Float(context.fps),
            Value::Int(context.layer.into()),
        ]),
    );
    let getoption = vm.native_with(
        getoption,
        Box::new([
            options,
            camera,
            script_name,
            Value::Float(context.screen.1.into()),
        ]),
    );
    let pixel_arg = match retry.or_else(|| context.pixels.clone().map(Arc::new)) {
        Some(pixels) => {
            let data = PixelData::shared(vm, state, pixels);
            vm.create_userdata(data)
        }
        None => Value::Nil,
    };
    let pixel_natives = [
        "getpixel",
        "putpixel",
        "copypixel",
        "getpixeldata",
        "putpixeldata",
        "pixeloption",
    ]
    .map(|name| {
        let name_value = Value::Str(vm.intern_str(name));
        (
            name,
            vm.native_with(pixel_api, Box::new([state_arg, name_value, pixel_arg])),
        )
    });

    let mut builder = vm
        .new_table()
        .with("ox", Value::Float(0.0))
        .with("oy", Value::Float(0.0))
        .with("oz", Value::Float(0.0))
        .with("cx", Value::Float(0.0))
        .with("cy", Value::Float(0.0))
        .with("cz", Value::Float(0.0))
        .with("rx", Value::Float(0.0))
        .with("ry", Value::Float(0.0))
        .with("rz", Value::Float(0.0))
        .with("zoom", Value::Float(1.0))
        .with("aspect", Value::Float(0.0))
        .with("alpha", Value::Float(1.0))
        .with("x", Value::Float(context.base.map_or(0.0, |b| b.x)))
        .with("y", Value::Float(context.base.map_or(0.0, |b| b.y)))
        .with("z", Value::Float(context.base.map_or(0.0, |b| b.z)))
        .with("index", Value::Int(0))
        .with("num", Value::Int(1))
        .with("layer", Value::Int(i64::from(context.layer)))
        .with("frame", Value::Int(i64::from(context.frame)))
        .with("time", Value::Float(context.time()))
        .with("totalframe", Value::Int(i64::from(context.totalframe)))
        .with("totaltime", Value::Float(context.totaltime()))
        .with("framerate", Value::Float(context.fps))
        .with("screen_w", Value::Int(i64::from(context.screen.0)))
        .with("screen_h", Value::Int(i64::from(context.screen.1)))
        .with("load", load)
        .with("draw", draw)
        .with("effect", effect)
        .with("setoption", setoption)
        .with("setfont", setfont)
        .with("drawpoly", drawpoly)
        .with("copybuffer", copybuffer)
        .with("setanchor", setanchor)
        .with("interpolation", interpolation)
        .with("getinfo", getinfo)
        .with("getvalue", getvalue)
        .with("getoption", getoption)
        .with("rand", rand)
        .with("getaudio", getaudio);
    if let Some(param) = param {
        builder = builder.with("param", param);
    }
    builder = builder.with("script_name", script_name);
    for (name, value) in entries {
        builder = builder.with(name, value);
    }
    for (name, stub) in stubs {
        builder = builder.with(name, stub);
    }
    for (name, native) in pixel_natives {
        builder = builder.with(name, native);
    }
    builder.build()
}

/// Every string remains rooted by the host tables throughout collection. Use its
/// VM byte slice identity so repeated snapshots need neither a copy nor a rescan.
#[derive(Default)]
struct OutputPool {
    strings: BTreeMap<(*const u8, usize), Arc<str>>,
    pixels: std::collections::BTreeSet<*const ScriptPixels>,
    string_bytes: usize,
    pixel_bytes: usize,
}

impl OutputPool {
    fn string(&mut self, value: Value) -> Result<Arc<str>, ScriptDrawError> {
        let Value::Str(value) = value else {
            return Ok(Arc::default());
        };
        let bytes = value.as_bytes();
        let key = (bytes.as_ptr(), bytes.len());
        if let Some(shared) = self.strings.get(&key) {
            return Ok(Arc::clone(shared));
        }
        let text = String::from_utf8_lossy(bytes);
        self.string_bytes = self.string_bytes.saturating_add(text.len());
        if self.string_bytes > MAX_OUTPUT_STRING_BYTES {
            return Err(ScriptDrawError::Runtime(
                "script output string budget exceeded".into(),
            ));
        }
        let shared: Arc<str> = Arc::from(text.as_ref());
        self.strings.insert(key, Arc::clone(&shared));
        Ok(shared)
    }

    fn pixels(&mut self, image: &Arc<ScriptPixels>) -> Result<(), ScriptDrawError> {
        if self.pixels.insert(Arc::as_ptr(image)) {
            self.pixel_bytes = self.pixel_bytes.saturating_add(image.rgba.len());
            if self.pixel_bytes > MAX_PIXEL_BYTES {
                return Err(ScriptDrawError::Runtime(
                    "script output pixel budget exceeded".into(),
                ));
            }
        }
        Ok(())
    }
}

fn collect_output(
    vm: &mut Vm,
    state: Gc<Table>,
    obj: Gc<Table>,
    finished: bool,
) -> Result<ScriptDrawOutput, ScriptDrawError> {
    let mut pool = OutputPool::default();
    let mut output = ScriptDrawOutput {
        transform: ScriptTransform::read(vm, obj),
        ..ScriptDrawOutput::default()
    };
    if let Value::Table(draws) = field(vm, state, "draws") {
        for index in 1..=draws.len().min(MAX_SPRITE_DRAWS) {
            let Value::Table(record) = draws.get_int(index) else {
                continue;
            };
            let resource = match field(vm, record, "resource") {
                Value::Table(resource) => read_resource(vm, resource, &mut pool)?,
                _ => None,
            };
            let target = read_target(vm, record);
            let blend = read_blend(vm, record, target);
            let font = match field(vm, record, "font") {
                Value::Table(font) => read_font(vm, font, &mut pool)?,
                _ => ScriptFont::default(),
            };
            output.draws.push(ScriptDraw {
                after_effect: read_number(vm, record, "after_effect").unwrap_or_default() as usize,
                transform: ScriptTransform::read(vm, record),
                font,
                resource,
                quad: read_quad(vm, record),
                blend,
                target,
                antialias: read_antialias(vm, record),
                culling: read_culling(vm, record),
            });
        }
    }
    // A draw to the virtual buffer alone does not replace the final frame draw.
    if finished
        && !output
            .draws
            .iter()
            .any(|d| d.target == ScriptDrawTarget::Frame)
    {
        let resource = match field(vm, state, "resource") {
            Value::Table(resource) => read_resource(vm, resource, &mut pool)?,
            _ => None,
        };
        if let Some(resource) = resource {
            output.implicit_draw = true;
            let font = match field(vm, state, "font") {
                Value::Table(font) => read_font(vm, font, &mut pool)?,
                _ => ScriptFont::default(),
            };
            output.draws.push(ScriptDraw {
                after_effect: 0,
                transform: ScriptTransform::read(vm, obj),
                font,
                resource: Some(resource),
                quad: None,
                blend: read_blend(vm, state, ScriptDrawTarget::Frame),
                target: ScriptDrawTarget::Frame,
                antialias: read_antialias(vm, state),
                culling: read_culling(vm, state),
            });
        }
    }
    if let Value::Table(effects) = field(vm, state, "effects") {
        for index in 1..=effects.len().min(MAX_EFFECTS) {
            output.effects.push(match effects.get_int(index) {
                Value::Bool(true) => ScriptEffectCall::ContinueStack,
                Value::Userdata(value) => ScriptEffectCall::LayerFilter(
                    *value
                        .downcast::<ScriptFilter>()
                        .ok_or(ScriptDrawError::InvalidInput)?,
                ),
                _ => return Err(ScriptDrawError::InvalidInput),
            });
        }
    }
    if let Value::Table(ops) = field(vm, state, "buffer_ops") {
        for index in 1..=ops.len().min(MAX_BUFFER_OPS) {
            let Value::Table(record) = ops.get_int(index) else {
                continue;
            };
            let after_draw = match field(vm, record, "after") {
                Value::Int(count) => count.max(0) as usize,
                _ => continue,
            };
            if let Value::Userdata(value) = field(vm, record, "operation") {
                let transfer = if let Some(batch) = value.downcast::<frame::Batch>() {
                    batch.take()
                } else {
                    value
                        .downcast::<ScriptBufferTransfer>()
                        .ok_or(ScriptDrawError::InvalidInput)?
                        .clone()
                };
                output.buffer_ops.push(ScriptBufferOp {
                    after_draw,
                    transfer,
                    font: ScriptFont::default(),
                });
                continue;
            }
            let destination = pool.string(field(vm, record, "destination"))?;
            if destination.is_empty() {
                continue;
            }
            let resource = match field(vm, record, "resource") {
                Value::Table(resource) => read_resource(vm, resource, &mut pool)?,
                _ => None,
            };
            let font = match field(vm, record, "font") {
                Value::Table(font) => read_font(vm, font, &mut pool)?,
                _ => ScriptFont::default(),
            };
            output.buffer_ops.push(ScriptBufferOp {
                after_draw,
                transfer: ScriptBufferTransfer::BufferFromResource {
                    destination,
                    resource,
                },
                font,
            });
        }
    }
    if let Value::Table(options) = field(vm, state, "options") {
        // The state stores (name, value) pairs; the stride keeps a string VALUE from
        // being read as the next pair's name.
        let pair_count = options.len() / 2;
        for pair in 0..pair_count.min(MAX_OPTIONS) {
            let key = options.get_int(pair * 2 + 1);
            let value = options.get_int(pair * 2 + 2);
            if matches!(key, Value::Str(_)) {
                output
                    .options
                    .push((pool.string(key)?, effect_value(value, &mut pool)?));
            }
        }
    }
    Ok(output)
}

/// `obj.load([type], …)`: selects the resource subsequent draws place.
fn load(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let state = host_state(vm, function)?;
    // A missing or non-string type is not an error: classic returns before it
    // touches the image (classic ExEdit), so the current resource stays.
    let Some(kind) = string_arg(vm, function, arguments, 0) else {
        return Ok(0);
    };
    // A failed load leaves the object empty, not backed by the input layer.
    set_table_field(vm, state, "has_input", Value::Bool(false))?;
    set_table_field(vm, state, "projected", Value::Bool(false))?;
    match kind.as_bytes() {
        b"figure" => {
            let name = string_arg(vm, function, arguments, 1)
                .ok_or_else(|| host_error(vm, "obj.load expects a figure name"))?;
            let color = number_arg(vm, function, arguments, 2).map(|value| value as i64);
            if matches!(name.as_str(), "纯色" | "背景" | "背景图" | "background") {
                let obj = obj_table(vm, state)?;
                let size = number_arg(vm, function, arguments, 3)
                    .unwrap_or(100.0)
                    .round_ties_even()
                    .min(16384.0);
                let line = number_arg(vm, function, arguments, 4)
                    .unwrap_or(4000.0)
                    .round_ties_even();
                if size <= 0.0 || line <= 0.0 {
                    clear_resource(vm, state)?;
                    return Ok(vm.nat_return(function, &[Value::Bool(false)]));
                }
                // Classic checks line against the nominal size, then replaces
                // the rectangle dimensions with the actual screen bounds.
                let line = if 2.0 * line < size { line as i64 } else { 0 };
                let (w, h) = (vm.nat_upval(function, 1), vm.nat_upval(function, 2));
                let kind = Value::Str(vm.intern_str("background"));
                let resource = vm
                    .new_table()
                    .with("kind", kind)
                    .with("color", Value::Int(color.unwrap_or(0xffffff) & 0xffffff))
                    .with("width", w)
                    .with("height", h)
                    .with("line", Value::Int(line))
                    .build();
                set_table_field(vm, state, "resource", Value::Table(resource))?;
                set_table_field(vm, obj, "w", w)?;
                set_table_field(vm, obj, "h", h)?;
                return Ok(vm.nat_return(function, &[Value::Bool(true)]));
            }
            // The figure dialog's default size, and the unit the object-file import
            // already uses: the value is the drawn half-extent.
            let size = number_arg(vm, function, arguments, 3)
                .unwrap_or(30.0)
                .max(0.0);
            let line = number_arg(vm, function, arguments, 4)
                .unwrap_or(0.0)
                .max(0.0);
            let round = bool_arg(vm, function, arguments, 5).unwrap_or(false);
            let aspect = number_arg(vm, function, arguments, 6)
                .unwrap_or(0.0)
                .clamp(-1.0, 1.0);
            let kind = Value::Str(vm.intern_str("figure"));
            let name_value = Value::Str(vm.intern_str(&name));
            let resource = vm
                .new_table()
                .with("kind", kind)
                .with("name", name_value)
                .with("color", color.map_or(Value::Nil, Value::Int))
                .with("size", Value::Float(size))
                .with("line", Value::Float(line))
                .with("round", Value::Bool(round))
                .with("aspect", Value::Float(aspect))
                .build();
            set_table_field(vm, state, "resource", Value::Table(resource))?;
            // obj.w/obj.h are pixel counts; a positive aspect squeezes horizontally.
            let obj = obj_table(vm, state)?;
            let width = (size * 2.0 * (1.0 - aspect.max(0.0))).round() as i64;
            let height = (size * 2.0 * (1.0 + aspect.min(0.0))).round() as i64;
            set_table_field(vm, resource, "width", Value::Int(width))?;
            set_table_field(vm, resource, "height", Value::Int(height))?;
            set_table_field(vm, obj, "w", Value::Int(width))?;
            set_table_field(vm, obj, "h", Value::Int(height))?;
            Ok(vm.nat_return(function, &[Value::Bool(true)]))
        }
        b"framebuffer" | b"tempbuffer" | b"tmp" => {
            let frame = kind == "framebuffer";
            let known = if frame {
                Some(screen_dimensions(vm, function))
            } else {
                temp_dimensions(vm, state)
            };
            let (w, h) = if arguments > 1 {
                let [x, y, w, h] = [1, 2, 3, 4].map(|i| {
                    i64::from(super::globals::lua_integer(
                        number_arg(vm, function, arguments, i).unwrap_or_default(),
                    ))
                });
                if x < 0
                    || y < 0
                    || !valid_temp_size(w, h)
                    || x > MAX_SCRIPT_DIMENSION - w
                    || y > MAX_SCRIPT_DIMENSION - h
                    || known.is_some_and(|(tw, th)| x + w > tw || y + h > th)
                {
                    clear_resource(vm, state)?;
                    return Ok(vm.nat_return(function, &[Value::Bool(false)]));
                }
                let op = if frame {
                    ScriptBufferTransfer::CaptureFrame {
                        destination: "obj".into(),
                        x: x as u32,
                        y: y as u32,
                        width: w as u32,
                        height: h as u32,
                    }
                } else {
                    ScriptBufferTransfer::LoadTempRegion {
                        x: x as u32,
                        y: y as u32,
                        width: w as u32,
                        height: h as u32,
                    }
                };
                record_operation(vm, state, op)?;
                (w, h)
            } else if frame {
                capture_frame(vm, state, function, "obj")?
            } else {
                let source = buffer_resource(vm, "tmp")?;
                record_transfer(vm, state, "obj", source)?;
                known.unwrap_or_default()
            };
            select_object_buffer(vm, state, w, h)?;
            Ok(vm.nat_return(function, &[Value::Bool(true)]))
        }
        b"image" | b"picture" => {
            // Classic reads the path with lua_tostring and clears the image when
            // it is not a string (classic ExEdit); it does not raise.
            let path = string_arg(vm, function, arguments, 1).unwrap_or_default();
            // ExEdit resolves a script's image against the script's own directory and
            // then the package's script root; an absolute path passes through.
            let obj = obj_table(vm, state)?;
            clear_resource(vm, state)?;
            let Some(resolved) =
                resolve_module_path(vm, state, &path).filter(|path| !path.is_empty())
            else {
                return Ok(vm.nat_return(function, &[Value::Bool(false)]));
            };
            let resource = if let Value::Userdata(loader) = field(vm, state, "decoder") {
                let decoder = loader.downcast::<ImageDecoder>().expect("host decoder").0;
                let limits = match field(vm, state, "limits") {
                    Value::Table(table) => table,
                    _ => state,
                };
                let remaining = read_number(vm, limits, "image_bytes")
                    .unwrap_or(MAX_PIXEL_BYTES as f64) as usize;
                let loads = read_number(vm, limits, "image_loads").unwrap_or(0.0) as i64;
                if loads >= MAX_DRAWS || remaining == 0 {
                    return Err(host_error(vm, "image load budget exceeded"));
                }
                set_table_field(vm, limits, "image_loads", Value::Int(loads + 1))?;
                let Some(image) = decoder(Path::new(&resolved)).filter(ScriptPixels::valid) else {
                    return Ok(vm.nat_return(function, &[Value::Bool(false)]));
                };
                let left = remaining
                    .checked_sub(image.rgba.len())
                    .ok_or_else(|| host_error(vm, "image load budget exceeded"))?;
                set_table_field(vm, limits, "image_bytes", Value::Int(left as i64))?;
                set_table_field(vm, obj, "w", Value::Int(image.width))?;
                set_table_field(vm, obj, "h", Value::Int(image.height))?;
                let data = PixelData::new(vm, state, image);
                pixel_resource(vm, data)
            } else {
                let kind = Value::Str(vm.intern_str("image"));
                let path = Value::Str(vm.intern_str(&resolved));
                Value::Table(vm.new_table().with("kind", kind).with("path", path).build())
            };
            set_table_field(vm, state, "resource", resource)?;
            Ok(vm.nat_return(function, &[Value::Bool(true)]))
        }
        b"movie" => {
            let obj = obj_table(vm, state)?;
            clear_resource(vm, state)?;
            let Value::Str(raw) = vm.nat_arg(function, arguments, 1) else {
                return Ok(0);
            };
            let Some(path) = local_media_path(vm, state, raw.as_bytes())? else {
                return Ok(0);
            };
            let time = if arguments > 2 {
                number_arg(vm, function, arguments, 2).unwrap_or(0.0)
            } else {
                match vm.nat_upval(function, 3) {
                    Value::Float(time) => time,
                    _ => 0.0,
                }
            };
            let alpha = if arguments > 3 {
                match vm.nat_arg(function, arguments, 3) {
                    Value::Bool(value) => value,
                    Value::Int(value) => value != 0,
                    Value::Float(value) => value != 0.0,
                    _ => false,
                }
            } else {
                false
            };
            let Value::Userdata(files) = field(vm, state, "movie_files") else {
                return Err(need_media(vm, state));
            };
            let files = files
                .downcast::<movie::Files>()
                .expect("host movie decoder");
            let Some(movie) = files.clone().read(vm, path, time, alpha)? else {
                return Ok(0);
            };
            let data = PixelData::shared(vm, state, Arc::clone(&movie.pixels));
            let resource = pixel_resource(vm, data);
            set_table_field(vm, state, "resource", resource)?;
            set_table_field(vm, obj, "w", Value::Int(movie.pixels.width))?;
            set_table_field(vm, obj, "h", Value::Int(movie.pixels.height))?;
            Ok(vm.nat_return(function, &[Value::Float(movie.duration)]))
        }
        b"text" => {
            let text = string_arg(vm, function, arguments, 1)
                .ok_or_else(|| host_error(vm, "obj.load expects the text to draw"))?;
            let speed = number_arg(vm, function, arguments, 2)
                .unwrap_or(0.0)
                .max(0.0);
            let time = number_arg(vm, function, arguments, 3)
                .unwrap_or(0.0)
                .max(0.0);
            let align = number_arg(vm, function, arguments, 4).unwrap_or(4.0) as i64;
            set_text_resource(vm, state, function, text, speed, time, align)
        }
        // With no explicit type, classic ExEdit auto-detects files and treats an
        // otherwise unrecognised single string as text.  The latter is common in
        // custom objects that display a computed label such as "40.0%".
        _ if arguments == 1 => set_text_resource(vm, state, function, kind, 0.0, 0.0, 4),
        _ => Err(unsupported_error(vm, &format!("obj.load(\"{kind}\")"))),
    }
}

/// A load that cannot supply an image leaves the object image empty: classic
/// clears the image state and returns instead of raising. `image_cleared`
/// records that the emptiness is known, so a later filter can do nothing rather
/// than ask for pixels it will never get.
fn clear_resource(vm: &mut Vm, state: Gc<Table>) -> Result<(), LuaError> {
    set_table_field(vm, state, "resource", Value::Nil)?;
    let obj = obj_table(vm, state)?;
    set_table_field(vm, obj, "w", Value::Int(0))?;
    set_table_field(vm, obj, "h", Value::Int(0))?;
    set_table_field(vm, state, "image_cleared", Value::Bool(true))
}

fn set_text_resource(
    vm: &mut Vm,
    state: Gc<Table>,
    function: u32,
    text: String,
    speed: f64,
    time: f64,
    align: i64,
) -> Result<u32, LuaError> {
    let kind = Value::Str(vm.intern_str("text"));
    let text_value = Value::Str(vm.intern_str(&text));
    let resource = vm
        .new_table()
        .with("kind", kind)
        .with("text", text_value)
        .with("speed", Value::Float(speed))
        .with("time", Value::Float(time))
        .with("align", Value::Int(align))
        .build();
    set_table_field(vm, state, "resource", Value::Table(resource))?;
    let obj = obj_table(vm, state)?;
    // Shaping and outlining are native work the VM cannot count, so charge the
    // string before measuring: a load repeated in a loop must pay for each one.
    charge_text(vm, text.len())?;
    let measured = match field(vm, state, "text_measure") {
        Value::Userdata(value) => {
            let font = match field(vm, state, "font") {
                Value::Table(font) => read_font(vm, font, &mut OutputPool::default()).ok(),
                _ => None,
            };
            font.and_then(|font| {
                value
                    .downcast::<TextMeasure>()
                    .and_then(|measure| measure.0.measure(&font, &text, speed, time, align))
            })
        }
        _ => None,
    };
    // A measured size belongs to the resource as well as to `obj`: a filter
    // resizes the resource and a buffer copy keeps the bounds the script saw.
    // A failed measurement stays unknown rather than becoming a zero size.
    let (width, height) = match measured {
        Some((width, height)) => {
            set_table_field(vm, resource, "width", Value::Int(width))?;
            set_table_field(vm, resource, "height", Value::Int(height))?;
            (width, height)
        }
        None => (0, 0),
    };
    set_table_field(vm, obj, "w", Value::Int(width))?;
    set_table_field(vm, obj, "h", Value::Int(height))?;
    Ok(vm.nat_return(function, &[Value::Bool(true)]))
}

/// Charges native text measurement to the VM's instruction allowance, mirroring
/// the source charge: eight bytes of text hold roughly one Lua statement.
fn charge_text(vm: &mut Vm, bytes: usize) -> Result<(), LuaError> {
    let remaining = vm.instr_budget_remaining().unwrap_or(0) - bytes.div_ceil(8) as i64;
    vm.set_instr_budget(Some(remaining.max(0)));
    if remaining <= 0 {
        return Err(host_error(
            vm,
            "script exceeded its instruction allowance while measuring text",
        ));
    }
    Ok(())
}

/// `obj.draw([ox, oy, oz, zoom, alpha, rx, ry, rz])`: snapshots the current state and
/// records one draw. Arguments override the matching obj fields for this draw only.
fn draw(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    record_draw(vm, function, arguments, Value::Nil, None)
}

fn record_draw(
    vm: &mut Vm,
    function: u32,
    arguments: u32,
    poly: Value,
    alpha_override: Option<f64>,
) -> Result<u32, LuaError> {
    let state = host_state(vm, function)?;
    let draws = match field(vm, state, "draws") {
        Value::Table(draws) => draws,
        _ => return Err(host_error(vm, "script host state lost")),
    };
    let resource = field(vm, state, "resource");
    let sprite = poly.is_nil()
        && matches!(resource, Value::Table(r)
        if matches!(field(vm, r, "sprite"), Value::Bool(true)));
    if draws.len() >= MAX_SPRITE_DRAWS {
        return Err(host_error(vm, "script draw limit exceeded"));
    }
    if !sprite {
        let ordinary = read_number(vm, state, "ordinary_draws").unwrap_or(0.0) as i64;
        if ordinary >= MAX_DRAWS {
            return Err(host_error(vm, "script draw limit exceeded"));
        }
        set_table_field(vm, state, "ordinary_draws", Value::Int(ordinary + 1))?;
    }
    let obj = obj_table(vm, state)?;
    let ox = arg_or_field(vm, function, arguments, 0, obj, "ox");
    let oy = arg_or_field(vm, function, arguments, 1, obj, "oy");
    let oz = arg_or_field(vm, function, arguments, 2, obj, "oz");
    let zoom = arg_or_field(vm, function, arguments, 3, obj, "zoom");
    let alpha = arg_or_field(vm, function, arguments, 4, obj, "alpha");
    let rx = arg_or_field(vm, function, arguments, 5, obj, "rx");
    let ry = arg_or_field(vm, function, arguments, 6, obj, "ry");
    let rz = arg_or_field(vm, function, arguments, 7, obj, "rz");
    let cx = field(vm, obj, "cx");
    let cy = field(vm, obj, "cy");
    let cz = field(vm, obj, "cz");
    let aspect = field(vm, obj, "aspect");
    let blend = field(vm, state, "blend");
    let drawtarget = field(vm, state, "drawtarget");
    let antialias = field(vm, state, "antialias");
    let culling = field(vm, state, "culling");
    let font = field(vm, state, "font");
    let Value::Table(effects) = field(vm, state, "effects") else {
        return Err(host_error(vm, "script host state lost"));
    };
    let resource = snapshot_pixels(vm, resource);
    let record = vm
        .new_table()
        .with("after_effect", Value::Int(effects.len()))
        .with("ox", ox)
        .with("oy", oy)
        .with("oz", oz)
        .with("zoom", zoom)
        .with("alpha", alpha_override.map_or(alpha, Value::Float))
        .with("rx", rx)
        .with("ry", ry)
        .with("rz", rz)
        .with("cx", cx)
        .with("cy", cy)
        .with("cz", cz)
        .with("aspect", aspect)
        .with("blend", blend)
        .with("drawtarget", drawtarget)
        .with("antialias", antialias)
        .with("culling", culling)
        .with("resource", resource)
        .with("font", font)
        .with("poly", poly)
        .build();
    let index = draws.len() + 1;
    table_set(vm, draws, Value::Int(index), Value::Table(record))?;
    if read_target(vm, state) == ScriptDrawTarget::Frame {
        frame::invalidate(vm, state);
    }
    Ok(vm.nat_return(function, &[]))
}

/// `obj.drawpoly(x0,y0,z0, …, x3,y3,z3[, u0,v0, …, u3,v3, alpha])`: maps the current
/// resource onto a quadrilateral in object coordinates. Classic reads every argument
/// with `lua_tonumber` (classic ExEdit), so a table or string is zero rather than
/// an error: a script that passes a vertex list gets a degenerate quad that draws
/// nothing, exactly as on the original.
fn drawpoly(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let mut points = [[0.0; 3]; 4];
    for (index, slot) in points.iter_mut().flatten().enumerate() {
        let argument = u32::try_from(index).expect("bounded by 12");
        *slot = number_arg(vm, function, arguments, argument).unwrap_or(0.0);
    }
    // Twelve corners, then optionally eight texture coordinates, then an alpha.
    // Classic multiplies each argument by 4096 for its 12.12 drawing units, so
    // the Lua values are plain pixels, and a partial texture list simply leaves
    // the unnamed corners at zero (classic ExEdit).
    let uv = (arguments >= 13).then(|| read_uv(vm, function, arguments, 12));
    // The last argument is a 12-bit transparency, not an opacity:
    // `alpha = 0x1000 - trunc(v * 0x1000)` (classic ExEdit).
    let alpha = (arguments >= 21).then(|| {
        let transparency = (number_arg(vm, function, arguments, 20).unwrap_or_default() * 4096.0)
            .trunc()
            .clamp(0.0, 4096.0);
        (4096.0 - transparency) / 4096.0
    });
    let poly = vm.new_table().build();
    for (corner, point) in points.iter().enumerate() {
        for (coordinate, value) in point.iter().enumerate() {
            let index = i64::try_from(corner * 3 + coordinate).expect("bounded by 12");
            table_set(vm, poly, Value::Int(index + 1), Value::Float(*value))?;
        }
    }
    set_table_field(vm, poly, "count", Value::Int(12))?;
    if let Some(uv) = uv {
        for (coordinate, value) in uv.iter().enumerate() {
            let index = i64::try_from(coordinate).expect("bounded by 8") + 12;
            table_set(vm, poly, Value::Int(index + 1), Value::Float(*value))?;
        }
        set_table_field(vm, poly, "uv", Value::Int(8))?;
    }
    // No positional draw overrides: drawpoly arguments are vertices.
    record_draw(vm, function, 0, Value::Table(poly), alpha)
}

/// Reads eight texture coordinates starting at `base`.
fn read_uv(vm: &mut Vm, function: u32, arguments: u32, base: u32) -> [f64; 8] {
    let mut uv = [0.0; 8];
    for (index, slot) in uv.iter_mut().enumerate() {
        let argument = base + u32::try_from(index).expect("bounded by 8");
        *slot = number_arg(vm, function, arguments, argument).unwrap_or(0.0);
    }
    uv
}

fn screen_dimensions(vm: &Vm, function: u32) -> (i64, i64) {
    let [w, h] = [1, 2].map(|i| lua_number(vm.nat_upval(function, i)).expect("host screen") as i64);
    (w, h)
}

fn capture_frame(
    vm: &mut Vm,
    state: Gc<Table>,
    function: u32,
    destination: &str,
) -> Result<(i64, i64), LuaError> {
    let (w, h) = screen_dimensions(vm, function);
    if !valid_temp_size(w, h) {
        return Err(host_error(vm, "invalid frame buffer dimensions"));
    }
    record_operation(
        vm,
        state,
        ScriptBufferTransfer::CaptureFrame {
            destination: destination.into(),
            x: 0,
            y: 0,
            width: w as u32,
            height: h as u32,
        },
    )?;
    Ok((w, h))
}

/// `obj.copybuffer(dst, src)`: the frame is a source, never a destination.
fn copybuffer(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let state = host_state(vm, function)?;
    let destination = string_arg(vm, function, arguments, 0)
        .ok_or_else(|| host_error(vm, "obj.copybuffer expects a destination"))?;
    let source = string_arg(vm, function, arguments, 1)
        .ok_or_else(|| host_error(vm, "obj.copybuffer expects a source"))?;
    if matches!(source.as_str(), "frm" | "frame" | "framebuffer") {
        match destination.as_str() {
            "obj" | "object" => {
                let (w, h) = capture_frame(vm, state, function, "obj")?;
                set_table_field(vm, state, "projected", Value::Bool(false))?;
                select_object_buffer(vm, state, w, h)?;
            }
            "tmp" | "tempbuffer" => {
                let (w, h) = capture_frame(vm, state, function, "tmp")?;
                set_table_field(vm, state, "tmp_w", Value::Int(w))?;
                set_table_field(vm, state, "tmp_h", Value::Int(h))?;
            }
            _ => {
                return Err(unsupported_error(
                    vm,
                    &format!("obj.copybuffer(\"{destination}\", \"{source}\")"),
                ));
            }
        }
        return Ok(vm.nat_return(function, &[Value::Bool(true)]));
    }
    // The object's image as a destination changes the current resource; as a source
    // it is the current resource snapshot.
    match destination.as_str() {
        "obj" | "object" => {
            let name = match source.as_str() {
                "tmp" | "tempbuffer" => "tmp".to_owned(),
                other if other.starts_with("cache:") => other.to_owned(),
                _ => {
                    return Err(unsupported_error(
                        vm,
                        &format!("obj.copybuffer(\"obj\", \"{source}\")"),
                    ));
                }
            };
            // Copy into a snapshot of the object's own: a later write to the source
            // buffer must not change what the object already took.
            // Earlier draws have already consumed the previous object snapshot
            // when the renderer reaches this transfer, so one private slot suffices.
            let source_resource = buffer_resource(vm, &name)?;
            record_transfer(vm, state, "obj", source_resource)?;
            set_table_field(vm, state, "projected", Value::Bool(false))?;
            let (w, h) = if name == "tmp" {
                temp_dimensions(vm, state).unwrap_or_default()
            } else {
                (0, 0)
            };
            select_object_buffer(vm, state, w, h)?;
        }
        destination_key
            if destination_key == "tmp"
                || destination_key == "tempbuffer"
                || destination_key.starts_with("cache:") =>
        {
            let destination = if destination_key == "tempbuffer" {
                "tmp".to_owned()
            } else {
                destination_key.to_owned()
            };
            let resource = match source.as_str() {
                "obj" | "object" => field(vm, state, "resource"),
                "tmp" | "tempbuffer" => buffer_resource(vm, "tmp")?,
                other if other.starts_with("cache:") => buffer_resource(vm, other)?,
                _ => {
                    return Err(unsupported_error(
                        vm,
                        &format!("obj.copybuffer(\"{destination_key}\", \"{source}\")"),
                    ));
                }
            };
            record_transfer(vm, state, &destination, resource)?;
            if destination == "tmp" && !matches!(source.as_str(), "tmp" | "tempbuffer") {
                let (w, h) = if let Value::Table(t) = resource {
                    (field(vm, t, "width"), field(vm, t, "height"))
                } else {
                    (Value::Nil, Value::Nil)
                };
                set_table_field(vm, state, "tmp_w", w)?;
                set_table_field(vm, state, "tmp_h", h)?;
            }
        }
        _ => {
            return Err(unsupported_error(
                vm,
                &format!("obj.copybuffer(\"{destination}\", …)"),
            ));
        }
    }
    Ok(vm.nat_return(function, &[]))
}

fn valid_temp_size(w: i64, h: i64) -> bool {
    (1..=MAX_SCRIPT_DIMENSION).contains(&w) && (1..=MAX_SCRIPT_DIMENSION).contains(&h)
}

fn temp_dimensions(vm: &mut Vm, state: Gc<Table>) -> Option<(i64, i64)> {
    let w = read_number(vm, state, "tmp_w")? as i64;
    let h = read_number(vm, state, "tmp_h")? as i64;
    valid_temp_size(w, h).then_some((w, h))
}

fn select_object_buffer(vm: &mut Vm, state: Gc<Table>, w: i64, h: i64) -> Result<(), LuaError> {
    let Value::Table(resource) = buffer_resource(vm, "obj")? else {
        unreachable!()
    };
    set_table_field(vm, resource, "width", Value::Int(w))?;
    set_table_field(vm, resource, "height", Value::Int(h))?;
    set_table_field(vm, state, "resource", Value::Table(resource))?;
    let obj = obj_table(vm, state)?;
    set_table_field(vm, obj, "w", Value::Int(w))?;
    set_table_field(vm, obj, "h", Value::Int(h))
}

fn record_operation(
    vm: &mut Vm,
    state: Gc<Table>,
    op: ScriptBufferTransfer,
) -> Result<(), LuaError> {
    let record = record_transfer(vm, state, "", Value::Nil)?;
    let data = vm.create_userdata(op);
    set_table_field(vm, record, "operation", data)
}

/// Records one transfer at the current point in the draw sequence.
fn record_transfer(
    vm: &mut Vm,
    state: Gc<Table>,
    destination: &str,
    resource: Value,
) -> Result<Gc<Table>, LuaError> {
    let draws = match field(vm, state, "draws") {
        Value::Table(draws) => draws,
        _ => return Err(host_error(vm, "script host state lost")),
    };
    let ops = match field(vm, state, "buffer_ops") {
        Value::Table(ops) => ops,
        _ => return Err(host_error(vm, "script host state lost")),
    };
    if ops.len() >= MAX_BUFFER_OPS {
        return Err(host_error(vm, "script buffer transfer limit exceeded"));
    }
    let record = vm.new_table().build();
    set_table_field(vm, record, "after", Value::Int(draws.len()))?;
    let destination = Value::Str(vm.intern_str(destination));
    set_table_field(vm, record, "destination", destination)?;
    let font_snapshot = match field(vm, state, "font") {
        Value::Table(font) => Value::Table(font),
        _ => Value::Nil,
    };
    set_table_field(vm, record, "font", font_snapshot)?;
    let resource = snapshot_pixels(vm, resource);
    set_table_field(vm, record, "resource", resource)?;
    let index = ops.len() + 1;
    table_set(vm, ops, Value::Int(index), Value::Table(record))?;
    Ok(record)
}

/// A buffer resource table for `name`.
fn buffer_resource(vm: &mut Vm, name: &str) -> Result<Value, LuaError> {
    let kind = Value::Str(vm.intern_str("buffer"));
    let name_value = Value::Str(vm.intern_str(name));
    let resource = vm
        .new_table()
        .with("kind", kind)
        .with("name", name_value)
        .build();
    Ok(Value::Table(resource))
}

/// `get` and `put` select independent images. Bulk views always use the object.
fn pixel_api(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let name = match vm.nat_upval(function, 1) {
        Value::Str(name) => String::from_utf8_lossy(name.as_bytes()).into_owned(),
        _ => return Err(host_error(vm, "script host state lost")),
    };
    let state = host_state(vm, function)?;
    if name == "pixeloption" {
        let key = string_arg(vm, function, arguments, 0).unwrap_or_default();
        let value = string_arg(vm, function, arguments, 1).unwrap_or_default();
        match (key.as_str(), value.as_str()) {
            ("type", "rgb" | "col" | "yc") => set_table_field_str(vm, state, "pixel_type", &value)?,
            ("get" | "put", "obj" | "frm") => {
                let target = if key == "get" {
                    "get_frame"
                } else {
                    "put_frame"
                };
                set_table_field(vm, state, target, Value::Bool(value == "frm"))?;
            }
            ("blend", _) => {
                let mode = vm.nat_arg(function, arguments, 1);
                if !mode.is_nil()
                    && !lua_number(mode)
                        .is_some_and(|n| n.fract() == 0.0 && (0.0..=9.0).contains(&n))
                {
                    return Err(unsupported_error(vm, "obj.pixeloption(blend)"));
                }
                set_table_field(vm, state, "pixel_blend", mode)?;
            }
            _ => {
                return Err(unsupported_error(
                    vm,
                    &format!("obj.pixeloption({key}, {value})"),
                ));
            }
        }
        return Ok(vm.nat_return(function, &[]));
    }
    if name == "putpixeldata" && arguments != 1 {
        return Err(unsupported_error(
            vm,
            "obj.putpixeldata with target or dimensions",
        ));
    }
    let get_frame = matches!(name.as_str(), "getpixel" | "copypixel")
        && matches!(field(vm, state, "get_frame"), Value::Bool(true));
    let put_frame = matches!(name.as_str(), "putpixel" | "copypixel")
        && matches!(field(vm, state, "put_frame"), Value::Bool(true));
    let Value::Userdata(frame_data) = field(vm, state, "frame_pixels") else {
        return Err(host_error(vm, "script host state lost"));
    };
    let frame = frame_data.downcast::<frame::FramePixels>().unwrap();
    let current = field(vm, state, "resource");
    // The no-argument forms query bounds, not pixels. Use the resource's
    // own dimensions (not writable obj.w/h) without binding the one retry
    // raster. Zero can mean an unmeasured cache, so keep the fallback.
    let dimensions_only = arguments == 0 && matches!(name.as_str(), "getpixel" | "putpixel");
    if dimensions_only && (get_frame || put_frame) {
        return Ok(vm.nat_return(
            function,
            &[Value::Int(frame.size.0), Value::Int(frame.size.1)],
        ));
    }
    if dimensions_only
        && let Value::Table(resource) = current
        && let (Value::Int(w), Value::Int(h)) =
            (field(vm, resource, "width"), field(vm, resource, "height"))
        && w > 0
        && h > 0
    {
        return Ok(vm.nat_return(function, &[Value::Int(w), Value::Int(h)]));
    }
    let coordinate = |vm: &mut Vm, i| {
        let n = number_arg(vm, function, arguments, i).unwrap_or(f64::NAN);
        i64::from(super::globals::lua_integer(n))
    };
    let index = |vm: &mut Vm, i, (w, h): (i64, i64)| {
        let (x, y) = (coordinate(vm, i), coordinate(vm, i + 1));
        (x >= 0
            && x < w
            && y >= 0
            && y < h
            && w <= MAX_SCRIPT_DIMENSION
            && h <= MAX_SCRIPT_DIMENSION)
            .then(|| (y * w + x) as u32)
    };
    // A clipped copy must not force the other image to be rasterized.
    let frame_dst = if put_frame {
        let Some(dst) = index(vm, 0, frame.size) else {
            return Ok(0);
        };
        Some(dst)
    } else {
        None
    };
    let frame_src = if get_frame {
        let Some(src) = index(vm, if name == "copypixel" { 2 } else { 0 }, frame.size) else {
            return if name == "getpixel" {
                Ok(vm.nat_return(function, &[Value::Int(0); 4]))
            } else {
                Ok(0)
            };
        };
        Some(src)
    } else {
        None
    };
    let needs_object = match name.as_str() {
        "getpixel" => !get_frame,
        "putpixel" => !put_frame,
        "copypixel" => !get_frame || !put_frame,
        _ => true,
    };
    let (pixels, data) = if needs_object {
        let (slot, data) = object_pixels(vm, function, state, current)?;
        (slot, Some(data))
    } else {
        (Value::Nil, None)
    };
    let (width, height) = data
        .as_ref()
        .map_or((0, 0), |d| (d.image.width, d.image.height));
    if dimensions_only {
        return Ok(vm.nat_return(function, &[Value::Int(width), Value::Int(height)]));
    }
    let arg = |vm: &mut Vm, i| number_arg(vm, function, arguments, i).unwrap_or_default();
    let offset = |vm: &mut Vm, i| index(vm, i, (width, height)).map(|i| i as usize * 4);
    let slot = match &pixels {
        Value::Userdata(value) => value.downcast::<CurrentPixels>(),
        _ => None,
    };
    let read_pixel = |src: usize| {
        if let Some(yc) =
            slot.and_then(|slot| slot.yc.borrow().as_ref().map(|plane| plane[src / 4]))
        {
            Pixel::Yc(yc)
        } else {
            let image = &data.as_ref().unwrap().image;
            Pixel::Rgba(image.rgba[src..src + 4].try_into().unwrap())
        }
    };
    match name.as_str() {
        "putpixel" | "copypixel" => {
            let Some(dst) = frame_dst.map(|i| i as usize * 4).or_else(|| offset(vm, 0)) else {
                return Ok(0);
            };
            let pixel = if let Some(src) = frame_src {
                frame.read(vm, src)?
            } else if name == "copypixel" {
                let Some(src) = offset(vm, 2) else {
                    return Ok(0);
                };
                read_pixel(src)
            } else {
                match read_string(vm, state, "pixel_type").as_deref() {
                    Some("yc") => Pixel::Yc([2, 3, 4, 5].map(|i| arg(vm, i) as i32 as i16)),
                    Some("rgb") => Pixel::packed(
                        (arg(vm, 2) as i32 as u32) << 16
                            | (arg(vm, 3) as i32 as u32) << 8
                            | arg(vm, 4) as i32 as u32
                            | (arg(vm, 5) as i32 as u32) << 24,
                    ),
                    _ => Pixel::packed(
                        arg(vm, 2) as i32 as u32 | ((arg(vm, 3) * 255.0) as i32 as u32) << 24,
                    ),
                }
            };
            let mode = read_number(vm, state, "pixel_blend").map(|v| v as u8);
            if let Some(index) = frame_dst {
                frame.write(vm, state, index, pixel, mode)?;
                return Ok(0);
            }
            let pixel = if let Some(mode) = mode {
                pixel.over(read_pixel(dst), mode)
            } else {
                pixel
            };
            // Release the read view before writing. Consecutive writes to the
            // same object must not consume a full-image copy per pixel.
            if let Some(current) = slot {
                drop(data);
                current.write(vm, dst, pixel)?;
            } else {
                let current = CurrentPixels::new(data.unwrap());
                current.write(vm, dst, pixel)?;
                let resource = current.into_resource(vm);
                set_table_field(vm, state, "resource", resource)?;
            }
            Ok(0)
        }
        "getpixel" => {
            let kind = string_arg(vm, function, arguments, 2)
                .or_else(|| read_string(vm, state, "pixel_type"))
                .unwrap_or_else(|| "col".to_owned());
            let pixel = if let Some(src) = frame_src {
                frame.read(vm, src)?
            } else if let Some(src) = offset(vm, 0) {
                read_pixel(src)
            } else {
                return Ok(vm.nat_return(function, &[Value::Int(0); 4]));
            };
            if kind == "yc" {
                return Ok(vm.nat_return(function, &pixel.yc().map(|v| Value::Int(v.into()))));
            }
            let [r, g, b, a] = pixel.rgba();
            match kind.as_bytes() {
                b"col" => Ok(vm.nat_return(
                    function,
                    &[
                        Value::Int(i64::from(r) << 16 | i64::from(g) << 8 | i64::from(b)),
                        Value::Float(f64::from(pixel.yc()[3]) / 4096.0),
                    ],
                )),
                b"rgb" => Ok(vm.nat_return(
                    function,
                    &[
                        Value::Int(i64::from(r)),
                        Value::Int(i64::from(g)),
                        Value::Int(i64::from(b)),
                        Value::Int(i64::from(a)),
                    ],
                )),
                _ => Err(unsupported_error(
                    vm,
                    &format!("obj.getpixel(x, y, \"{kind}\")"),
                )),
            }
        }
        "getpixeldata" => {
            let mut copy = data.unwrap();
            for index in 0..arguments {
                match string_arg(vm, function, arguments, index).as_deref() {
                    Some("alloc") => (),
                    Some("work") => copy.writable(vm)?.rgba.fill(0),
                    _ => return Err(unsupported_error(vm, "obj.getpixeldata(option)")),
                }
            }
            let result = vm.create_userdata(copy);
            Ok(vm.nat_return(function, &[result, Value::Int(width), Value::Int(height)]))
        }
        "putpixeldata" => {
            let written = PixelData::from_value(vm.nat_arg(function, arguments, 0))
                .ok_or_else(|| host_error(vm, "obj.putpixeldata expects getpixeldata's result"))?;
            if (written.image.width, written.image.height) != (width, height) {
                return Err(host_error(vm, "obj.putpixeldata: image size mismatch"));
            }
            // A new resource per write keeps previous draws and transfers intact.
            let resource = pixel_resource(vm, written);
            set_table_field(vm, state, "resource", resource)?;
            Ok(vm.nat_return(function, &[Value::Bool(true)]))
        }
        _ => Err(unsupported_error(vm, &format!("obj.{name}"))),
    }
}

/// A retry supplies one object raster. Never reuse it after another load/copy.
fn object_pixels(
    vm: &mut Vm,
    function: u32,
    state: Gc<Table>,
    current: Value,
) -> Result<(Value, PixelData), LuaError> {
    if let Value::Table(resource) = current {
        let slot = field(vm, resource, "pixels");
        if let Some(data) = PixelData::from_value(slot) {
            return Ok((slot, data));
        }
    }
    let Some(data) = PixelData::from_value(vm.nat_upval(function, 2)) else {
        return Err(host_error(vm, PIXEL_REQUEST_MARKER));
    };
    match field(vm, state, "pixel_source") {
        Value::Nil => set_table_field(
            vm,
            state,
            "pixel_source",
            if current.is_nil() {
                Value::Bool(false)
            } else {
                current
            },
        )?,
        Value::Bool(false) if current.is_nil() => (),
        Value::Table(bound) if matches!(current,Value::Table(t) if t.as_ptr()==bound.as_ptr()) => {}
        _ => {
            return Err(unsupported_error(
                vm,
                "pixel reads from multiple object images",
            ));
        }
    }
    Ok((Value::Nil, data))
}

/// The mutable slot is private to the host. Draws and transfers snapshot
/// the Arc rather than retaining a reference to this slot.
struct CurrentPixels {
    data: std::cell::RefCell<PixelData>,
    // Only the live object needs sub-byte precision. Draw and bulk snapshots
    // are RGBA by contract, so never clone the signed plane into them.
    yc: std::cell::RefCell<Option<Vec<Yc>>>,
}
impl LuaUserdata for CurrentPixels {}

fn snapshot_pixels(vm: &mut Vm, resource: Value) -> Value {
    if let Value::Table(table) = resource
        && let Some(data) = PixelData::from_value(field(vm, table, "pixels"))
    {
        return pixel_resource(vm, data);
    }
    resource
}

fn pixel_resource(vm: &mut Vm, data: PixelData) -> Value {
    CurrentPixels::new(data).into_resource(vm)
}

impl CurrentPixels {
    fn new(data: PixelData) -> Self {
        Self {
            data: data.into(),
            yc: Default::default(),
        }
    }

    fn write(&self, vm: &mut Vm, dst: usize, pixel: Pixel) -> Result<(), LuaError> {
        let mut data = self.data.borrow_mut();
        let mut yc = self.yc.borrow_mut();
        if matches!(pixel, Pixel::Yc(_)) && yc.is_none() {
            let pixels = data.image.rgba.as_chunks::<4>().0;
            data.budget.charge(vm, pixels.len() * size_of::<Yc>())?;
            *yc = Some(pixels.iter().map(|&rgba| Pixel::Rgba(rgba).yc()).collect());
        }
        data.writable(vm)?.rgba[dst..dst + 4].copy_from_slice(&pixel.rgba());
        if let Some(plane) = yc.as_mut() {
            plane[dst / 4] = pixel.yc();
        }
        Ok(())
    }

    fn into_resource(mut self, vm: &mut Vm) -> Value {
        let data = self.data.get_mut();
        let (width, height) = (data.image.width, data.image.height);
        let pixels = vm.create_userdata(self);
        let kind = Value::Str(vm.intern_str("pixels"));
        Value::Table(
            vm.new_table()
                .with("kind", kind)
                .with("width", Value::Int(width))
                .with("height", Value::Int(height))
                .with("pixels", pixels)
                .build(),
        )
    }
}

/// Lua keeps a compact view of the RGBA bytes. Reads and snapshots share
/// storage; only a mutation of shared data incurs a bounded host allocation.
#[derive(Clone)]
struct PixelData {
    image: Arc<ScriptPixels>,
    budget: CopyBudget,
}

#[derive(Clone)]
struct CopyBudget(Rc<Cell<usize>>);
impl LuaUserdata for CopyBudget {}

impl CopyBudget {
    fn from_value(value: Value) -> Self {
        let Value::Userdata(value) = value else {
            unreachable!("host budget")
        };
        value.downcast::<Self>().expect("host budget").clone()
    }

    fn charge(&self, vm: &mut Vm, bytes: usize) -> Result<(), LuaError> {
        let left = self
            .0
            .get()
            .checked_sub(bytes)
            .ok_or_else(|| host_error(vm, "pixel copy budget exceeded"))?;
        self.0.set(left);
        Ok(())
    }
}

impl PixelData {
    fn new(vm: &mut Vm, state: Gc<Table>, image: ScriptPixels) -> Self {
        Self::shared(vm, state, Arc::new(image))
    }
    fn shared(vm: &mut Vm, state: Gc<Table>, image: Arc<ScriptPixels>) -> Self {
        Self {
            image,
            budget: CopyBudget::from_value(field(vm, state, "copy_budget")),
        }
    }
    fn from_value(value: Value) -> Option<Self> {
        let Value::Userdata(data) = value else {
            return None;
        };
        data.downcast::<Self>().cloned().or_else(|| {
            data.downcast::<CurrentPixels>()
                .map(|pixels| pixels.data.borrow().clone())
        })
    }
    fn writable(&mut self, vm: &mut Vm) -> Result<&mut ScriptPixels, LuaError> {
        if Arc::strong_count(&self.image) > 1 {
            self.budget.charge(vm, self.image.rgba.len())?;
        }
        Ok(Arc::make_mut(&mut self.image))
    }
    fn offset(&self, key: Value) -> Option<usize> {
        let index = lua_number(key)?;
        (index.fract() == 0.0 && index >= 1.0 && index <= self.image.rgba.len() as f64)
            .then(|| index as usize - 1)
    }
}

impl LuaUserdata for PixelData {
    fn add_methods<M: UserdataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::Len, |_, data, ()| {
            Ok(data.image.rgba.len() as i64)
        });
        m.add_meta_method(MetaMethod::Index, |_, data, (key,): (Value,)| {
            Ok(data
                .offset(key)
                .map_or(Value::Nil, |i| Value::Int(i64::from(data.image.rgba[i]))))
        });
        m.add_meta_method_mut(
            MetaMethod::NewIndex,
            |vm, data, (key, value): (Value, Value)| {
                if let Some(i) = data.offset(key)
                    && let Some(byte) = numeric_byte(value)
                {
                    data.writable(vm)?.rgba[i] = byte as u8;
                }
                Ok(())
            },
        );
    }
}

/// Read the original stack, not fields a script may have overwritten on `obj`.
fn getoption(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let Value::Userdata(data) = vm.nat_upval(function, 0) else {
        return Err(host_error(vm, "script options lost"));
    };
    let options = data.downcast::<ScriptOptions>().expect("host options");
    let name = string_arg(vm, function, arguments, 0)
        .ok_or_else(|| host_error(vm, "obj.getoption expects an option name"))?;
    match name.as_str() {
        "track_mode" => {
            let index = match vm.nat_arg(function, arguments, 1) {
                Value::Nil => 0,
                v => lua_number(v)
                    .filter(|v| v.fract() == 0.0)
                    .ok_or_else(|| unsupported_error(vm, "obj.getoption(\"track_mode\", index)"))?
                    as i64,
            };
            let Some(&mode) = options.track_modes.get(index as usize) else {
                return Ok(0);
            };
            Ok(vm.nat_return(function, &[Value::Int(mode.into())]))
        }
        "camera_param" => {
            let camera = match vm.nat_upval(function, 1) {
                Value::Userdata(data) => data.downcast::<ScriptCamera>().copied(),
                Value::Nil => None,
                _ => return Err(host_error(vm, "script camera state lost")),
            };
            let Value::Float(height) = vm.nat_upval(function, 3) else {
                return Err(host_error(vm, "script camera dimensions lost"));
            };
            let snapshot = ScriptCamera::snapshot(vm, camera, height);
            Ok(vm.nat_return(function, &[snapshot]))
        }
        "camera_mode" => Ok(vm.nat_return(
            function,
            &[Value::Int((!vm.nat_upval(function, 1).is_nil()).into())],
        )),
        // The renderer runs one whole image (index=0, num=1), never a
        // per-character invocation or an ExEdit settings-dialog overlay.
        "gui" | "multi_object" => Ok(vm.nat_return(function, &[Value::Bool(false)])),
        "script_name" => {
            let offset = match vm.nat_arg(function, arguments, 1) {
                Value::Nil => 0,
                v => lua_number(v).filter(|v| v.fract() == 0.0).ok_or_else(|| {
                    unsupported_error(vm, "obj.getoption(\"script_name\", position)")
                })? as isize,
            };
            let script = if offset == 0 {
                vm.nat_upval(function, 2)
            } else {
                let skip = bool_arg(vm, function, arguments, 2).unwrap_or(false);
                Value::Str(vm.intern_str(options.neighbour(offset, skip).unwrap_or_default()))
            };
            Ok(vm.nat_return(function, &[script]))
        }
        "section_num" => Ok(vm.nat_return(
            function,
            &[Value::Int(options.stack.midpoints.len() as i64 + 1)],
        )),
        other => Err(unsupported_error(
            vm,
            &format!("obj.getoption(\"{other}\")"),
        )),
    }
}

fn getinfo(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let state = host_state(vm, function)?;
    let name = string_arg(vm, function, arguments, 0)
        .ok_or_else(|| host_error(vm, "obj.getinfo expects an information name"))?;
    let value = match name.as_str() {
        "saving" | "保存中" => vm.nat_upval(function, 1),
        // AviUtl2 filter objects ask this to branch between object and buffer work.
        "filter" => vm.nat_upval(function, 2),
        "image_max" => {
            let limit = Value::Int(MAX_SCRIPT_DIMENSION);
            return Ok(vm.nat_return(function, &[limit, limit]));
        }
        "script_path" => {
            let mut path = read_string(vm, state, "module_dir")
                .or_else(|| read_string(vm, state, "module_root"))
                .unwrap_or_default();
            if !path.is_empty() && !path.ends_with(['/', '\\']) {
                path.push(std::path::MAIN_SEPARATOR);
            }
            Value::Str(vm.intern_str(&path))
        }
        _ => return Err(unsupported_error(vm, &format!("obj.getinfo({name:?})"))),
    };
    Ok(vm.nat_return(function, &[value]))
}

/// Query stored inputs rather than mutable Lua fields. The optional time
/// offset starts at section zero, a midpoint, or the inclusive end (-1).
fn getvalue(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let Value::Userdata(data) = vm.nat_upval(function, 5) else {
        return Err(host_error(vm, "script options lost"));
    };
    let options = data.downcast::<ScriptOptions>().expect("host options");
    let fps = lua_number(vm.nat_upval(function, 6)).expect("host fps");
    let end_time = lua_number(vm.nat_upval(function, 4)).unwrap_or_default();
    let time = match vm.nat_arg(function, arguments, 1) {
        Value::Nil => None,
        value => {
            let seconds = lua_number(value)
                .ok_or_else(|| unsupported_error(vm, "obj.getvalue(effect, item)"))?;
            let origin = match vm.nat_arg(function, arguments, 2) {
                Value::Nil => 0.0,
                v => match lua_number(v).filter(|n| n.fract() == 0.0) {
                    Some(0.0) => 0.0,
                    Some(section) if section > 0.0 => options
                        .stack
                        .midpoints
                        .get(section as usize - 1)
                        .map_or(end_time, |&frame| f64::from(frame) / fps),
                    Some(_) => end_time,
                    None => {
                        return Err(unsupported_error(vm, "obj.getvalue(target, time, section)"));
                    }
                },
            };
            Some(origin + seconds)
        }
    };
    let target = vm.nat_arg(function, arguments, 0);
    let mut name = match target {
        Value::Str(name) if matches!(name.as_bytes(), b"0" | b"1" | b"2" | b"3") => {
            format!("track.track{}", name.as_bytes()[0] as char)
        }
        Value::Str(name) => String::from_utf8_lossy(name.as_bytes()).into_owned(),
        value => {
            let index = lua_number(value)
                .filter(|i| (0.0..=3.0).contains(i) && i.fract() == 0.0)
                .ok_or_else(|| unsupported_error(vm, "obj.getvalue"))?;
            format!("track.track{}", index as i64)
        }
    };
    if !name.starts_with("track.") {
        name.make_ascii_lowercase();
    }
    let mut field_name = name.as_str();
    if let Some((layer, key)) = name
        .strip_prefix("layer")
        .and_then(|rest| rest.split_once('.'))
    {
        let Ok(layer @ 1..=100) = layer.parse::<i32>() else {
            return Ok(0);
        };
        let seconds = time
            .or_else(|| lua_number(vm.nat_upval(function, 3)))
            .unwrap_or_default();
        let offset = (seconds * fps).round() as i32;
        if let Some(layers) = &options.layers {
            let remaining = Cell::new(vm.instr_budget_remaining().unwrap_or(0));
            let sampled = layers.sample(layer, key, offset, seconds, &remaining);
            vm.set_instr_budget(Some(remaining.get()));
            return Ok(match sampled {
                Some(value) => vm.nat_return(function, &[Value::Float(value)]),
                None => 0,
            });
        }
        // In a standalone invocation the caller is the only known object.
        if lua_number(vm.nat_upval(function, 7)) != Some(f64::from(layer))
            || offset < 0
            || offset > (end_time * fps).round() as i32
        {
            return Ok(0);
        }
        field_name = key;
    }
    let value = if let Some(track) = field_name.strip_prefix("track.") {
        if let Some(sampled) = time.and_then(|t| sampled_curve_value(vm, function, &name, t)) {
            sampled
        } else if let Value::Table(tracks) = vm.nat_upval(function, 0) {
            field(vm, tracks, track)
        } else {
            Value::Nil
        }
    } else if field_name == "time" {
        time.map_or_else(|| vm.nat_upval(function, 3), Value::Float)
    } else if matches!(
        field_name,
        "x" | "y" | "z" | "rx" | "ry" | "rz" | "cx" | "cy" | "cz" | "zoom" | "aspect" | "alpha"
    ) {
        if let Some(sampled) = time.and_then(|t| sampled_curve_value(vm, function, field_name, t)) {
            sampled
        } else if let Value::Table(base) = vm.nat_upval(function, 1) {
            field(vm, base, field_name)
        } else {
            Value::Nil
        }
    } else {
        return Err(unsupported_error(vm, &format!("obj.getvalue(\"{name}\")")));
    };
    Ok(vm.nat_return(function, &[value]))
}

/// The curve host data `obj.getvalue(field, time)` samples. Keeping the resolved
/// keyframes native lets the query reuse the document evaluator, so held, stepped and
/// eased segments answer the same as they do in the picture.
struct CurveSet {
    curves: Arc<BTreeMap<String, ScriptCurve>>,
    // A nested expression uses its own VM, outside the caller's instruction
    // counter. Bound distinct evaluations and reuse repeated frame queries.
    samples: std::cell::RefCell<BTreeMap<(String, i32), f64>>,
}

impl LuaUserdata for CurveSet {}

fn build_curve_host(vm: &mut Vm, base: Option<&ScriptBaseValues>) -> Value {
    match base {
        Some(base) if !base.curve.is_empty() => vm.create_userdata(CurveSet {
            curves: Arc::clone(&base.curve),
            samples: Default::default(),
        }),
        _ => Value::Nil,
    }
}

fn sampled_curve_value(vm: &mut Vm, function: u32, name: &str, seconds: f64) -> Option<Value> {
    let Value::Userdata(curves) = vm.nat_upval(function, 2) else {
        return None;
    };
    let curves = curves.downcast::<CurveSet>()?;
    let curve = curves.curves.get(name)?;
    let frame = curve.frame_at(seconds)?;
    let remaining = Cell::new(vm.instr_budget_remaining().unwrap_or(0));
    if curve.expression.is_none() {
        return curve
            .sample_frame(name, frame, &remaining)
            .map(Value::Float);
    }
    let key = (name.to_owned(), frame);
    let mut samples = curves.samples.borrow_mut();
    if let Some(&value) = samples.get(&key) {
        return Some(Value::Float(value));
    }
    // Return only unspent instructions, even when the nested call fails.
    let result = curve.sample_frame(name, frame, &remaining);
    vm.set_instr_budget(Some(remaining.get()));
    let value = result?;
    samples.insert(key, value);
    Some(Value::Float(value))
}

/// A byte written by a script: an integer or a float, clamped to 0..=255.
fn numeric_byte(value: Value) -> Option<i64> {
    lua_number(value).map(|value| value.round().clamp(0.0, 255.0) as i64)
}

/// `obj.setanchor(name, num, …)`: the editor's draggable anchor points. They are an
/// editing affordance — the values a user dragged are stored with the object and
/// arrive through the parameter injection, so rendering has nothing to do here.
fn setanchor(_vm: &mut Vm, _function: u32, _arguments: u32) -> Result<u32, LuaError> {
    Ok(0)
}

fn effect_parameters(
    vm: &mut Vm,
    function: u32,
    arguments: u32,
    name: &str,
    mut set: impl FnMut(&str, f64) -> bool,
) -> Result<(), LuaError> {
    if arguments.is_multiple_of(2) || arguments > 65 {
        return Err(host_error(
            vm,
            "obj.effect expects up to 32 parameter pairs",
        ));
    }
    for index in (1..arguments).step_by(2) {
        let key = string_arg(vm, function, arguments, index)
            .ok_or_else(|| host_error(vm, "obj.effect expects a parameter name"))?;
        // Generic effect controllers pass an empty name for unused slots.
        // Classic skips those pairs without even reading their values.
        if key.is_empty() {
            continue;
        }
        let value = match vm.nat_arg(function, arguments, index + 1) {
            Value::Int(v) => v as f64,
            Value::Bool(b) => f64::from(b),
            Value::Float(v) => v,
            // Classic reads every parameter with lua_tonumber: quoted track
            // values, checkbox flags and packed colours such as "0xffffff"
            // convert, and anything unreadable (including a non-numeric string,
            // nil, a table or a boolean) becomes zero instead of raising.
            _ => super::globals::number(vm, function, arguments, index + 1).unwrap_or_default(),
        };
        if !set(&key, value) {
            return Err(unsupported_error(
                vm,
                &format!("obj.effect({name:?}, {key:?})"),
            ));
        }
    }
    Ok(())
}

/// Non-fixed light filters first consume the current draw transform. Later
/// light filters on the same object reuse the canvas without a second draw.
fn project_object(vm: &mut Vm, state: Gc<Table>, obj: Gc<Table>) -> Result<(), LuaError> {
    let transform = ScriptTransform::read(vm, obj);
    record_operation(vm, state, ScriptBufferTransfer::ProjectObject(transform))?;
    for key in [
        "ox", "oy", "oz", "rx", "ry", "rz", "cx", "cy", "cz", "aspect",
    ] {
        set_table_field(vm, obj, key, Value::Float(0.0))?;
    }
    for key in ["alpha", "zoom"] {
        set_table_field(vm, obj, key, Value::Float(1.0))?;
    }
    set_table_field(vm, state, "projected", Value::Bool(true))
}

// Unknown dimensions (including text and cache buffers) aren't an empty object.
fn empty_object(vm: &mut Vm, state: Gc<Table>) -> bool {
    match field(vm, state, "resource") {
        Value::Table(r) if read_string(vm, r, "kind").as_deref() == Some("buffer") => false,
        Value::Table(r) => ["width", "height"]
            .iter()
            .any(|k| read_number(vm, r, k) == Some(0.0)),
        _ => !matches!(field(vm, state, "has_input"), Value::Bool(true)),
    }
}

/// `obj.effect([name, param, value, …])`.
fn effect(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let state = host_state(vm, function)?;
    let Value::Table(effects) = field(vm, state, "effects") else {
        return Err(host_error(vm, "script host state lost"));
    };
    let count = effects.len();
    let named = match field(vm, state, "named_effects") {
        Value::Int(n) => n,
        _ => 0,
    };
    if count + named >= MAX_EFFECTS {
        return Err(host_error(vm, "script effect limit exceeded"));
    }
    if arguments == 0 {
        table_set(vm, effects, Value::Int(count + 1), Value::Bool(true))?;
        return Ok(vm.nat_return(function, &[]));
    }
    let name = string_arg(vm, function, arguments, 0)
        .ok_or_else(|| host_error(vm, "obj.effect expects an effect name"))?;
    // the reference package's noise mask calls this unregistered name. Classic returns
    // before reading any pairs on a lookup miss; it does not run 扩散光.
    // Keep diagnosing other names, which may be real, unimplemented filters.
    if name == "放射光" {
        set_table_field(vm, state, "named_effects", Value::Int(named + 1))?;
        return Ok(vm.nat_return(function, &[]));
    }
    let unsupported = |vm: &mut Vm| unsupported_error(vm, &format!("obj.effect({name:?})"));
    let mapping = script_filter_mapping(&name).ok_or_else(|| unsupported(vm))?;
    // Classic returns before inspecting any tracks on an empty image. In
    // particular, a diagonal computed from 0/0 never gets applied to a layer.
    if mapping.effect_id == "diagonal_clipping" && empty_object(vm, state) {
        set_table_field(vm, state, "named_effects", Value::Int(named + 1))?;
        return Ok(vm.nat_return(function, &[]));
    }
    let (Value::Int(frame), Value::Float(time)) =
        (vm.nat_upval(function, 1), vm.nat_upval(function, 2))
    else {
        return Err(host_error(vm, "script frame lost"));
    };
    if mapping.effect_id == "vibration" {
        let mut vibration = vibration::Vibration::default();
        effect_parameters(vm, function, arguments, &name, |k, v| {
            (v as f32).is_finite() && vibration.set(k, v)
        })?;
        set_table_field(vm, state, "named_effects", Value::Int(named + 1))?;
        let obj = obj_table(vm, state)?;
        if !empty_object(vm, state) {
            for (key, delta) in ["ox", "oy", "oz"]
                .into_iter()
                .zip(vibration.offsets(frame as i32))
            {
                let base = (read_number(vm, obj, key).unwrap_or_default() * 4096.0) as i64 as i32;
                let value = f64::from(base.wrapping_add(delta)) / 4096.0;
                set_table_field(vm, obj, key, Value::Float(value))?;
            }
        }
        return Ok(vm.nat_return(function, &[]));
    }
    let screen = [3, 4].map(|i| lua_number(vm.nat_upval(function, i)).expect("host screen") as u32);
    let mut filter =
        ScriptFilter::new(mapping.effect_id, time, screen).ok_or_else(|| unsupported(vm))?;
    effect_parameters(vm, function, arguments, &name, |key, value| {
        filter.set(mapping, key, value, frame as i32)
    })?;
    if matches!(
        filter,
        ScriptFilter::QuarterTurns(0)
            | ScriptFilter::Mosaic { size: 1, .. }
            | ScriptFilter::Bevel { width: 0, .. }
            | ScriptFilter::Sharpen { strength: 0, .. }
            | ScriptFilter::Sharpen { radius: 0, .. }
            | ScriptFilter::Border { radius: 0, .. }
            | ScriptFilter::BorderBlur { radius: 0, .. }
            | ScriptFilter::Raster { width: 0, .. }
            | ScriptFilter::Raster { height: 0, .. }
    ) || matches!(filter, ScriptFilter::RadialBlur(r) if r.strength == 0)
        || matches!(filter, ScriptFilter::Glow(g) if g.intensity == 0)
        || matches!(filter, ScriptFilter::Noise(n) if n.strength == 0)
        || matches!(filter, ScriptFilter::Mask(m) if m.invert && m.figure_size().contains(&0))
    {
        // A no-op does not swap buffers or invalidate a live pixel view.
        set_table_field(vm, state, "named_effects", Value::Int(named + 1))?;
        return Ok(vm.nat_return(function, &[]));
    }
    let Value::Table(current) = field(vm, state, "resource") else {
        // A failed or pathless load left a known-empty image. Classic filters
        // that empty image and keeps running; there is nothing to draw.
        if matches!(field(vm, state, "image_cleared"), Value::Bool(true)) {
            set_table_field(vm, state, "named_effects", Value::Int(named + 1))?;
            return Ok(vm.nat_return(function, &[]));
        }
        if !matches!(field(vm, state, "animation"), Value::Bool(true)) {
            return Err(unsupported(vm));
        }
        // These operations need the logical object bounds, without the shape
        // raster's transparent gutter. Resume even without an explicit pixel read.
        if filter.needs_object_pixels() {
            return Err(host_error(vm, PIXEL_REQUEST_MARKER));
        }
        if matches!(
            filter,
            ScriptFilter::DirectionalBlur { fixed: false, .. }
                | ScriptFilter::RgbSplit(_)
                | ScriptFilter::Blur { fixed: false, .. }
        ) {
            let obj = obj_table(vm, state)?;
            let w = read_number(vm, obj, "w").unwrap_or_default() as u32;
            let h = read_number(vm, obj, "h").unwrap_or_default() as u32;
            if w > 0 && h > 0 {
                let (w, h) = filter.dimensions(w, h);
                set_table_field(vm, obj, "w", Value::Int(w.into()))?;
                set_table_field(vm, obj, "h", Value::Int(h.into()))?;
            }
        }
        let data = vm.create_userdata(filter);
        table_set(vm, effects, Value::Int(count + 1), data)?;
        return Ok(vm.nat_return(function, &[]));
    };
    set_table_field(vm, state, "named_effects", Value::Int(named + 1))?;
    // ExEdit skips filters on an empty object; dimensions alone may also
    // be unknown (text or a cache), so check the actual pixel resource.
    if PixelData::from_value(field(vm, current, "pixels")).is_some_and(|p| p.image.is_empty()) {
        return Ok(vm.nat_return(function, &[]));
    }
    // Only the initial filter materializes the current resource. Chained
    // filters can reuse the private slot after earlier draws have consumed it.
    if read_string(vm, current, "kind").as_deref() != Some("buffer")
        || read_string(vm, current, "name").as_deref() != Some("obj")
    {
        record_transfer(vm, state, "obj", Value::Table(current))?;
    }
    let obj = obj_table(vm, state)?;
    let [w, h] = if matches!(filter, ScriptFilter::Glow(g) if !g.fixed)
        && !matches!(field(vm, state, "projected"), Value::Bool(true))
    {
        project_object(vm, state, obj)?;
        screen
    } else {
        ["width", "height"].map(|k| read_number(vm, current, k).unwrap_or_default() as u32)
    };
    record_operation(vm, state, ScriptBufferTransfer::FilterObject(filter))?;
    let resource = buffer_resource(vm, "obj")?;
    if let Value::Table(buffer) = resource
        && w > 0
        && h > 0
    {
        let (width, height) = filter.dimensions(w, h);
        if width == 0 || height == 0 {
            let empty = PixelData::new(vm, state, ScriptPixels::empty());
            let resource = pixel_resource(vm, empty);
            set_table_field(vm, state, "resource", resource)?;
            set_table_field(vm, obj, "w", Value::Int(0))?;
            set_table_field(vm, obj, "h", Value::Int(0))?;
            return Ok(vm.nat_return(function, &[]));
        }
        if let ScriptFilter::ImageLoop { count, .. } = filter {
            let tile_width = width / count[0];
            if tile_width != w {
                // Classic compensates a reduced tile with its 16.16 zoom.
                let zoom = read_number(vm, obj, "zoom").unwrap_or(1.0);
                let fixed = (zoom * 65536.0).trunc() * f64::from(w) / f64::from(tile_width);
                set_table_field(vm, obj, "zoom", Value::Float(fixed.trunc() / 65536.0))?;
            }
        }
        // The polar image is centred on its new disc, not on a previous
        // crop or expansion. A sub-pixel band leaves the image untouched.
        if matches!(filter, ScriptFilter::Polar { .. }) && ScriptFilter::polar_band(w, h) != 0 {
            set_table_field(vm, obj, "cx", Value::Float(0.0))?;
            set_table_field(vm, obj, "cy", Value::Float(0.0))?;
        }
        // Keep the original pixels anchored. Lua can explicitly cancel the
        // half-pixel shift by editing obj.cx/cy after the operation.
        let shift = filter.center_shift((w, h), (width, height));
        for (key, shift) in ["cx", "cy"].into_iter().zip(shift) {
            if shift != 0.0 {
                let value = read_number(vm, obj, key).unwrap_or_default() + shift;
                set_table_field(vm, obj, key, Value::Float(value))?;
            }
        }
        set_table_field(vm, obj, "w", Value::Int(width.into()))?;
        set_table_field(vm, obj, "h", Value::Int(height.into()))?;
        set_table_field(vm, buffer, "width", Value::Int(width.into()))?;
        set_table_field(vm, buffer, "height", Value::Int(height.into()))?;
        if (1..=256).contains(&width) && (1..=256).contains(&height) {
            set_table_field(vm, buffer, "sprite", Value::Bool(true))?;
        }
    }
    set_table_field(vm, state, "resource", resource)?;
    Ok(vm.nat_return(function, &[]))
}

/// `obj.setoption(name, value)`.
fn setoption(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let state = host_state(vm, function)?;
    let name = string_arg(vm, function, arguments, 0)
        .ok_or_else(|| host_error(vm, "obj.setoption expects an option name"))?;
    let value = vm.nat_arg(function, arguments, 1);
    match name.as_bytes() {
        b"blend" => {
            // Classic (classic ExEdit) takes three shapes: fewer
            // than two arguments blends normally, a number (or numeric string)
            // is truncated to an integer and clamped to the four bits the
            // object stores, and a non-numeric string is looked up by name. A
            // nil, boolean or table value leaves the mode untouched instead of
            // failing the script.
            const NAMES: [&str; 10] = [
                "normal",
                "add",
                "sub",
                "multiply",
                "screen",
                "overlay",
                "lighten",
                "darken",
                "luma",
                "color_difference",
            ];
            let numeric = match value {
                Value::Int(_) | Value::Float(_) => lua_number(value),
                // Lua's lua_isnumber also accepts numeric strings.
                Value::Str(_) => super::globals::number(vm, function, arguments, 1).ok(),
                _ => None,
            };
            let blend = if arguments < 2 {
                NAMES[0].to_owned()
            } else if let Some(mode) = numeric {
                let mode = (mode.trunc().clamp(0.0, 15.0)) as usize;
                match NAMES.get(mode) {
                    Some(name) => (*name).to_owned(),
                    // Modes 10..=15 are accepted by classic but have no
                    // documented blend Freya can draw yet.
                    None => {
                        return Err(unsupported_error(
                            vm,
                            &format!("obj.setoption(blend, {mode})"),
                        ));
                    }
                }
            } else if let Value::Str(text) = value {
                String::from_utf8_lossy(text.as_bytes()).into_owned()
            } else {
                return Ok(0);
            };
            set_table_field_str(vm, state, "blend", &blend)?;
        }
        // Classic stores this as a flag: zero turns edge smoothing off and any
        // other integer leaves it on (classic ExEdit, bit 0x1000).
        b"antialias" => {
            // lua_tointeger reads nil, a boolean and a table as zero, which is
            // exactly the value that disables the flag.
            let raw = match value {
                Value::Int(_) | Value::Float(_) => lua_number(value).unwrap_or_default(),
                Value::Str(_) => {
                    super::globals::number(vm, function, arguments, 1).unwrap_or_default()
                }
                _ => 0.0,
            };
            // The flag reads an integer, so 0.1 is off rather than on.
            set_table_field(vm, state, "antialias", Value::Bool(raw as i32 != 0))?;
        }
        // Bit 0x800: zero shows both sides of a face, any other value culls the
        // back one. A failed or absent value reads as zero, as classic does.
        b"culling" => {
            let raw = match value {
                Value::Int(_) | Value::Float(_) => lua_number(value).unwrap_or_default(),
                Value::Str(_) => {
                    super::globals::number(vm, function, arguments, 1).unwrap_or_default()
                }
                _ => 0.0,
            };
            set_table_field(vm, state, "culling", Value::Bool(raw as i32 != 0))?;
        }
        b"drawtarget" | b"dst" => {
            let target = string_arg(vm, function, arguments, 1).ok_or_else(|| {
                host_error(vm, "obj.setoption(\"drawtarget\") expects a target name")
            })?;
            let target = match target.as_str() {
                "temp" | "tempbuffer" | "tmp" => "tempbuffer",
                "frame" | "framebuffer" | "frm" => "frame",
                _ => return Ok(0),
            };
            set_table_field_str(vm, state, "drawtarget", target)?;
            if target == "tempbuffer" && arguments > 2 {
                let [w, h] = [2, 3].map(|i| {
                    (number_arg(vm, function, arguments, i).unwrap_or_default() as i64)
                        .min(MAX_SCRIPT_DIMENSION)
                });
                if w < 0 || h < 0 {
                    return Err(host_error(vm, "invalid tempbuffer dimensions"));
                }
                // A zero side selects the existing canvas without resizing it.
                if w == 0 || h == 0 {
                    return Ok(0);
                }
                record_operation(
                    vm,
                    state,
                    ScriptBufferTransfer::ClearTemp {
                        width: w as u32,
                        height: h as u32,
                    },
                )?;
                set_table_field(vm, state, "tmp_w", Value::Int(w))?;
                set_table_field(vm, state, "tmp_h", Value::Int(h))?;
            }
        }
        _ => {
            // Other options (billboard, antialias, …) are recorded for the caller;
            // drawing does not act on them yet.
            let options = match field(vm, state, "options") {
                Value::Table(options) => options,
                _ => return Err(host_error(vm, "script host state lost")),
            };
            if options.len() < MAX_OPTIONS * 2 {
                let index = options.len() + 1;
                let name_key = Value::Str(vm.intern_str(&name));
                table_set(vm, options, Value::Int(index), name_key)?;
                table_set(vm, options, Value::Int(index + 1), value)?;
            }
        }
    }
    Ok(vm.nat_return(function, &[]))
}

/// `obj.setfont(name, size[, deco, colour, outline colour, bold, italic, …])`.
fn setfont(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let state = host_state(vm, function)?;
    let current = match field(vm, state, "font") {
        Value::Table(font) => font,
        _ => return Err(host_error(vm, "script host state lost")),
    };
    // Classic returns without restyling anything when the name is not a string
    // (classic ExEdit), and reads a missing size as zero.
    let Some(name) = string_arg(vm, function, arguments, 0) else {
        return Ok(0);
    };
    let size = number_arg(vm, function, arguments, 1).unwrap_or_default();
    // The state's font table is replaced, not mutated: a record taken by an earlier
    // draw aliases the table it read, so in-place writes would retroactively restyle
    // draws the script already emitted.
    let keys = [
        "name",
        "size",
        "deco",
        "color",
        "outline",
        "bold",
        "italic",
        "charspacing",
        "linespacing",
    ];
    let entries: Vec<(&'static str, Value)> = keys
        .into_iter()
        .map(|key| (key, current.get(Value::Str(vm.intern_str(key)))))
        .collect();
    let mut builder = vm.new_table();
    for (key, value) in entries {
        builder = builder.with(key, value);
    }
    let font = builder.build();
    set_table_field(vm, state, "font", Value::Table(font))?;
    set_table_field_str(vm, font, "name", &name)?;
    set_table_field(vm, font, "size", Value::Float(size))?;
    if let Some(deco) = number_arg(vm, function, arguments, 2) {
        set_table_field(vm, font, "deco", Value::Int(deco as i64))?;
    }
    if let Some(color) = number_arg(vm, function, arguments, 3) {
        set_table_field(vm, font, "color", Value::Int(color as i64))?;
    }
    if let Some(outline) = number_arg(vm, function, arguments, 4) {
        set_table_field(vm, font, "outline", Value::Int(outline as i64))?;
    }
    if let Some(bold) = bool_arg(vm, function, arguments, 5) {
        set_table_field(vm, font, "bold", Value::Bool(bold))?;
    }
    if let Some(italic) = bool_arg(vm, function, arguments, 6) {
        set_table_field(vm, font, "italic", Value::Bool(italic))?;
    }
    if let Some(spacing) = number_arg(vm, function, arguments, 7) {
        set_table_field(vm, font, "charspacing", Value::Float(spacing))?;
    }
    if let Some(spacing) = number_arg(vm, function, arguments, 8) {
        set_table_field(vm, font, "linespacing", Value::Float(spacing))?;
    }
    Ok(vm.nat_return(function, &[]))
}

/// `obj.rand(st, ed[, seed, frame])` uses the host frame, not mutable Lua fields.
fn rand(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let start = number_arg(vm, function, arguments, 0)
        .ok_or_else(|| host_error(vm, "obj.rand expects a range start"))? as i32;
    let end = number_arg(vm, function, arguments, 1)
        .ok_or_else(|| host_error(vm, "obj.rand expects a range end"))? as i32;
    let seed = number_arg(vm, function, arguments, 2).unwrap_or_default() as i32;
    let (Value::Int(id), Value::Int(current)) =
        (vm.nat_upval(function, 0), vm.nat_upval(function, 1))
    else {
        return Err(host_error(vm, "script random context lost"));
    };
    let frame = number_arg(vm, function, arguments, 3).unwrap_or(current as f64) as i32;
    // ExEdit mixes two object-specific fields. Approximate the first with the
    // stable clip id and the unavailable second with zero. Negative seeds
    // replace the entire object contribution, so they need no approximation.
    let base = if seed < 0 {
        seed.wrapping_neg()
    } else {
        (id as i32).wrapping_mul(1913).wrapping_add(seed)
    };
    let sample = exedit_random(base, frame);
    let lower = i64::from(start.min(end));
    let width = i64::from(start.max(end)) - lower + 1;
    Ok(vm.nat_return(function, &[Value::Int(lower + i64::from(sample) % width)]))
}

/// Fails the evaluation naming the API, so the caller falls back rather than renders a
/// guess.
fn unsupported(vm: &mut Vm, function: u32, _arguments: u32) -> Result<u32, LuaError> {
    let name = match vm.nat_upval(function, 0) {
        Value::Str(name) => String::from_utf8_lossy(name.as_bytes()).into_owned(),
        _ => "obj".to_owned(),
    };
    Err(unsupported_error(vm, &format!("obj.{name}")))
}

/// Classic ExEdit mixer. Signed shifts and remainder matter for negative
/// frames; the last arithmetic shift and XOR always clear the sign bit.
fn exedit_random(base: i32, frame: i32) -> i32 {
    let state = base.wrapping_add(frame ^ (frame << 7) ^ (frame >> 2));
    let value = super::exedit_random_step(state);
    value ^ (value >> 16)
}

// --- host plumbing ---------------------------------------------------------

fn need_media(vm: &mut Vm, state: Gc<Table>) -> LuaError {
    if let Err(error) = set_table_field(vm, state, "needs_media", Value::Bool(true)) {
        return error;
    }
    host_error(vm, MEDIA_REQUEST_MARKER)
}

/// Bound path work separately from the Lua heap. Do not send network paths
/// or protocol names to the filesystem or media backend.
fn local_media_path(vm: &mut Vm, state: Gc<Table>, raw: &[u8]) -> Result<Option<String>, LuaError> {
    if raw.is_empty() || raw.len() > 4096 || raw.contains(&0) {
        return Ok(None);
    }
    let Ok(path) = std::str::from_utf8(raw) else {
        return Ok(None);
    };
    if unsafe_script_path(path) {
        return Ok(None);
    }
    charge_source(vm, 8192 + raw.len())?;
    Ok(resolve_module_path(vm, state, path))
}

/// Rejects network paths, URI schemes and drive-relative Windows paths before
/// any filesystem probe. Drive-absolute paths (C:\...) are allowed only if the
/// caller later proves they live below a module root.
fn unsafe_script_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 4096 || path.contains('\0') {
        return true;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'\\' | b'/') && matches!(bytes[1], b'\\' | b'/') {
        return true;
    }
    if let Some((prefix, rest)) = path.split_once(':') {
        let drive = prefix.len() == 1 && prefix.as_bytes()[0].is_ascii_alphabetic();
        if !drive || !rest.starts_with(['\\', '/']) {
            return true;
        }
    }
    false
}

/// Resolves a path against the module roots recorded at setup. Both relative
/// paths (with either separator) and script-root absolute paths must remain
/// inside one of those roots after canonicalization.
fn resolve_module_path(vm: &mut Vm, state: Gc<Table>, path: &str) -> Option<String> {
    if unsafe_script_path(path) {
        return None;
    }
    let roots = ["module_dir", "module_root"]
        .into_iter()
        .filter_map(|key| read_string(vm, state, key))
        .filter_map(|root| Path::new(&root).canonicalize().ok())
        .collect::<Vec<_>>();
    if roots.is_empty() {
        return None;
    }
    let inside = |candidate: &Path| {
        let canonical = candidate.canonicalize().ok()?;
        roots
            .iter()
            .any(|root| canonical.starts_with(root) && canonical.is_file())
            .then(|| candidate.to_string_lossy().into_owned())
    };
    if Path::new(path).is_absolute() {
        return inside(Path::new(path)).or_else(|| {
            // A classic script sometimes appends a Windows suffix to script_path.
            let normalized = path.replace('\\', "/");
            inside(Path::new(&normalized))
        });
    }
    let relative = path.replace('\\', "/");
    for root in &roots {
        if let Some(found) = inside(&root.join(&relative)) {
            return Some(found);
        }
    }
    None
}

/// `dofile(path)`: run a Lua source file from the script's directories and
/// return its results. ExEdit's manual points at `dofile` for scripts larger
/// than one entry may hold, so the same two roots `require` uses bound it.
/// Executing code deserves a stricter check than reading an image: a path that
/// canonicalizes outside both roots is refused rather than run.
fn script_dofile(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let state = host_state(vm, function)?;
    dofile_with(vm, function, arguments, state, vm.nat_upval(function, 1))
}

/// `dofile` in a VM shared by several entries: the roots and encoding come from
/// the entry that calls this alias, not from the entry that bound it.
fn active_dofile(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let Value::Table(dispatch) = vm.nat_upval(function, 0) else {
        unreachable!("object dispatch")
    };
    let state = match field(vm, dispatch, "dofile_state") {
        Value::Table(state) => state,
        _ => return Err(host_error(vm, "script object is not active")),
    };
    let code_page = field(vm, dispatch, "dofile_code_page");
    dofile_with(vm, function, arguments, state, code_page)
}

fn dofile_with(
    vm: &mut Vm,
    function: u32,
    arguments: u32,
    state: Gc<Table>,
    code_page: Value,
) -> Result<u32, LuaError> {
    let Value::Str(raw) = vm.nat_arg(function, arguments, 0) else {
        return Err(host_error(
            vm,
            "bad argument #1 to 'dofile' (string expected)",
        ));
    };
    let requested = String::from_utf8_lossy(raw.as_bytes()).into_owned();
    charge_source(vm, requested.len())?;
    let refuse = |vm: &mut Vm| host_error(vm, &format!("cannot open {requested}"));
    let Some(resolved) = resolve_module_path(vm, state, &requested) else {
        return Err(refuse(vm));
    };
    let Ok(path) = Path::new(&resolved).canonicalize() else {
        return Err(refuse(vm));
    };
    let allowed = ["module_dir", "module_root"]
        .into_iter()
        .filter_map(|key| read_string(vm, state, key))
        .filter_map(|root| Path::new(&root).canonicalize().ok())
        .any(|root| path.starts_with(root));
    if !allowed {
        return Err(refuse(vm));
    }
    let Ok(file) = File::open(&path) else {
        return Err(refuse(vm));
    };
    let mut bytes = Vec::new();
    if !file
        .take(MAX_SCRIPT_BODY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_ok_and(|_| bytes.len() <= MAX_SCRIPT_BODY_BYTES)
    {
        return Err(host_error(vm, &format!("cannot read {requested}")));
    }
    charge_source(vm, bytes.len())?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    // Entry bodies arrive decoded; a loaded file normalizes the same way so text
    // keys and identifiers agree with the script that included it.
    let preferred = match code_page {
        Value::Int(code_page) => TextEncoding::from_legacy_code_page(code_page),
        _ => None,
    };
    let source = match std::str::from_utf8(bytes) {
        Ok(text) => Cow::Borrowed(text),
        Err(_) => Cow::Owned(TextEncoding::detect_legacy(bytes, preferred).decode(bytes)),
    };
    let chunk = vm
        .load(source.as_bytes(), format!("@{requested}").as_bytes())
        .map_err(|error| host_error(vm, &error.to_string()))?;
    let results = vm.call_value(Value::Closure(chunk), &[])?;
    Ok(vm.nat_return(function, &results))
}

fn host_state(vm: &mut Vm, function: u32) -> Result<Gc<Table>, LuaError> {
    match vm.nat_upval(function, 0) {
        Value::Table(state) => Ok(state),
        _ => Err(host_error(vm, "script host state lost")),
    }
}

fn obj_table(vm: &mut Vm, state: Gc<Table>) -> Result<Gc<Table>, LuaError> {
    match field(vm, state, "obj") {
        Value::Table(obj) => Ok(obj),
        _ => Err(host_error(vm, "script host state lost")),
    }
}

/// Reads a field by name, interning the key through the VM's string table.
fn field(vm: &mut Vm, table: Gc<Table>, name: &str) -> Value {
    table.get(Value::Str(vm.intern_str(name)))
}

fn set_table_field(
    vm: &mut Vm,
    table: Gc<Table>,
    name: &str,
    value: Value,
) -> Result<(), LuaError> {
    let key = Value::Str(vm.intern_str(name));
    table_set(vm, table, key, value)
}

/// String-valued [`set_table_field`]: interns the value before the table borrow starts.
fn set_table_field_str(
    vm: &mut Vm,
    table: Gc<Table>,
    name: &str,
    value: &str,
) -> Result<(), LuaError> {
    let value = Value::Str(vm.intern_str(value));
    set_table_field(vm, table, name, value)
}

/// Writes into a host table the way the VM's own `set_global` does: insert through the
/// heap, then re-gray the table so a newly written reference cannot be missed by the
/// collector.
fn table_set(vm: &mut Vm, table: Gc<Table>, key: Value, value: Value) -> Result<(), LuaError> {
    // SAFETY: the exclusive &mut Vm borrow means no other live reference and no
    // collection can run inside set().
    let result = unsafe { table.as_mut() }.set(&mut vm.heap, key, value);
    vm.heap.barrier_back(table.as_ptr() as *mut GcHeader);
    result.map_err(|_| host_error(vm, "script host state overflow"))
}

fn string_arg(vm: &mut Vm, function: u32, arguments: u32, index: u32) -> Option<String> {
    match vm.nat_arg(function, arguments, index) {
        Value::Str(value) => Some(String::from_utf8_lossy(value.as_bytes()).into_owned()),
        _ => None,
    }
}

fn number_arg(vm: &mut Vm, function: u32, arguments: u32, index: u32) -> Option<f64> {
    match vm.nat_arg(function, arguments, index) {
        Value::Int(value) => Some(value as f64),
        Value::Float(value) if value.is_finite() => Some(value),
        _ => None,
    }
}

fn bool_arg(vm: &mut Vm, function: u32, arguments: u32, index: u32) -> Option<bool> {
    // Lua's own truthiness: booleans pass through, any other value is true except
    // nil and false. Scripts pass 0/1 flags and dialog-defaulted numbers.
    let value = vm.nat_arg(function, arguments, index);
    match value {
        Value::Bool(value) => Some(value),
        Value::Nil => None,
        _ => Some(true),
    }
}

/// A draw argument, or the obj field it overrides when the script omitted it.
fn arg_or_field(
    vm: &mut Vm,
    function: u32,
    arguments: u32,
    index: u32,
    obj: Gc<Table>,
    name: &str,
) -> Value {
    match number_arg(vm, function, arguments, index) {
        Some(value) => Value::Float(value),
        None => field(vm, obj, name),
    }
}

fn read_string(vm: &mut Vm, table: Gc<Table>, name: &str) -> Option<String> {
    match field(vm, table, name) {
        Value::Str(value) => Some(String::from_utf8_lossy(value.as_bytes()).into_owned()),
        _ => None,
    }
}

fn read_blend(vm: &mut Vm, table: Gc<Table>, target: ScriptDrawTarget) -> ScriptBlend {
    match read_string(vm, table, "blend").as_deref() {
        Some("add") => ScriptBlend::Add,
        Some("sub") | Some("subtract") => ScriptBlend::Subtract,
        Some("mul") | Some("multiply") => ScriptBlend::Multiply,
        Some("screen") => ScriptBlend::Screen,
        Some("overlay") => ScriptBlend::Overlay,
        Some("lighten") => ScriptBlend::Lighten,
        Some("darken") => ScriptBlend::Darken,
        Some("luma") => ScriptBlend::Luma,
        Some("color_difference") => ScriptBlend::ColorDifference,
        Some("alpha_add") if target == ScriptDrawTarget::Temp => ScriptBlend::AlphaAdd,
        Some("alpha_max") if target == ScriptDrawTarget::Temp => ScriptBlend::AlphaMax,
        Some("alpha_sub") if target == ScriptDrawTarget::Temp => ScriptBlend::AlphaSub,
        Some("alpha_add2") if target == ScriptDrawTarget::Temp => ScriptBlend::AlphaAdd2,
        _ => ScriptBlend::Normal,
    }
}

/// Classic's `antialias` starts on and `obj.setoption("antialias", 0)` clears it.
fn read_antialias(vm: &mut Vm, table: Gc<Table>) -> bool {
    !matches!(field(vm, table, "antialias"), Value::Bool(false))
}

/// Classic's `culling` starts off and any nonzero `setoption` value sets it.
fn read_culling(vm: &mut Vm, table: Gc<Table>) -> bool {
    matches!(field(vm, table, "culling"), Value::Bool(true))
}

fn read_target(vm: &mut Vm, table: Gc<Table>) -> ScriptDrawTarget {
    match read_string(vm, table, "drawtarget").as_deref() {
        Some("tempbuffer") => ScriptDrawTarget::Temp,
        _ => ScriptDrawTarget::Frame,
    }
}

fn read_number(vm: &mut Vm, table: Gc<Table>, name: &str) -> Option<f64> {
    match field(vm, table, name) {
        Value::Int(value) => Some(value as f64),
        Value::Float(value) if value.is_finite() => Some(value),
        _ => None,
    }
}

fn read_font(
    vm: &mut Vm,
    font: Gc<Table>,
    pool: &mut OutputPool,
) -> Result<ScriptFont, ScriptDrawError> {
    let read_int = |vm: &mut Vm, name: &str| match field(vm, font, name) {
        Value::Int(value) => value,
        Value::Float(value) => value as i64,
        _ => 0,
    };
    Ok(ScriptFont {
        name: pool.string(field(vm, font, "name"))?,
        size: read_number(vm, font, "size").unwrap_or(30.0),
        deco: read_int(vm, "deco"),
        color: match field(vm, font, "color") {
            Value::Int(value) => Some(value),
            _ => None,
        },
        outline_color: match field(vm, font, "outline") {
            Value::Int(value) => Some(value),
            _ => None,
        },
        bold: matches!(field(vm, font, "bold"), Value::Bool(true)),
        italic: matches!(field(vm, font, "italic"), Value::Bool(true)),
        char_spacing: read_number(vm, font, "charspacing").unwrap_or(0.0),
        line_spacing: read_number(vm, font, "linespacing").unwrap_or(0.0),
    })
}

fn read_resource(
    vm: &mut Vm,
    resource: Gc<Table>,
    pool: &mut OutputPool,
) -> Result<Option<ScriptResource>, ScriptDrawError> {
    let Some(kind) = read_string(vm, resource, "kind") else {
        return Ok(None);
    };
    Ok(match kind.as_bytes() {
        b"background" => Some(ScriptResource::Background {
            width: read_number(vm, resource, "width").unwrap_or_default() as u32,
            height: read_number(vm, resource, "height").unwrap_or_default() as u32,
            color: read_number(vm, resource, "color").unwrap_or_default() as i64,
            line: read_number(vm, resource, "line").unwrap_or_default() as u32,
        }),
        b"figure" => Some(ScriptResource::Figure {
            name: pool.string(field(vm, resource, "name"))?,
            color: match field(vm, resource, "color") {
                Value::Int(value) => Some(value),
                _ => None,
            },
            size: read_number(vm, resource, "size").unwrap_or(30.0),
            line: read_number(vm, resource, "line").unwrap_or(0.0),
            round: matches!(field(vm, resource, "round"), Value::Bool(true)),
            aspect: read_number(vm, resource, "aspect")
                .unwrap_or(0.0)
                .clamp(-1.0, 1.0),
        }),
        b"text" => Some(ScriptResource::Text {
            text: pool.string(field(vm, resource, "text"))?,
            speed: read_number(vm, resource, "speed").unwrap_or(0.0),
            time: read_number(vm, resource, "time").unwrap_or(0.0),
            align: match field(vm, resource, "align") {
                Value::Int(value) => value,
                Value::Float(value) => value as i64,
                _ => 4,
            },
        }),
        b"pixels" => {
            let Some(data) = PixelData::from_value(field(vm, resource, "pixels")) else {
                return Ok(None);
            };
            pool.pixels(&data.image)?;
            Some(ScriptResource::Pixels(data.image))
        }
        b"buffer" => Some(ScriptResource::Buffer {
            name: pool.string(field(vm, resource, "name"))?,
        }),
        b"image" => Some(ScriptResource::Image {
            path: pool.string(field(vm, resource, "path"))?,
        }),
        _ => None,
    })
}

/// Reads one draw's `poly` record into a quad. The runtime writes twelve corner
/// coordinates and, when the call carried them, eight texture coordinates.
fn read_quad(vm: &mut Vm, record: Gc<Table>) -> Option<ScriptQuad> {
    let Value::Table(poly) = field(vm, record, "poly") else {
        return None;
    };
    if !matches!(field(vm, poly, "count"), Value::Int(12)) {
        return None;
    }
    let mut points = [[0.0; 3]; 4];
    for (index, slot) in points.iter_mut().flatten().enumerate() {
        let key = i64::try_from(index).expect("bounded by 12") + 1;
        if let Value::Float(value) = poly.get_int(key) {
            *slot = value;
        }
    }
    let uv = match field(vm, poly, "uv") {
        Value::Int(8) => {
            let mut uv = [0.0; 8];
            for (index, slot) in uv.iter_mut().enumerate() {
                let key = i64::try_from(index).expect("bounded by 8") + 13;
                if let Value::Float(value) = poly.get_int(key) {
                    *slot = value;
                }
            }
            Some(uv)
        }
        _ => None,
    };
    Some(ScriptQuad { points, uv })
}

fn effect_value(value: Value, pool: &mut OutputPool) -> Result<ScriptEffectValue, ScriptDrawError> {
    Ok(match value {
        Value::Int(value) => ScriptEffectValue::Number(value as f64),
        Value::Float(value) => ScriptEffectValue::Number(value),
        Value::Bool(value) => ScriptEffectValue::Bool(value),
        _ => ScriptEffectValue::Str(pool.string(value)?),
    })
}

/// Parses the dialog block (`name=value;name=value`) and sets each name as a global.
///
/// Values keep the type they carry: `true`/`false` as booleans, decimal and `0x…`
/// numbers as numbers, and everything else as the literal string. A name with no
/// value (`name=`) or a value the grammar cannot express stays out rather than being
/// invented.
fn set_dialog_globals(vm: &mut Vm, dialog: &str) -> Result<(), LuaError> {
    for item in super::dialog_items(dialog) {
        let Some((name, value)) = item.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let value = value.trim();
        let parsed = if value == "{}" {
            Value::Table(vm.new_table().build())
        } else if value.eq_ignore_ascii_case("true") {
            Value::Bool(true)
        } else if value.eq_ignore_ascii_case("false") {
            Value::Bool(false)
        } else if let Some(hex) = value
            .strip_prefix("0x")
            .or_else(|| value.strip_prefix("0X"))
            .and_then(|hex| i64::from_str_radix(hex, 16).ok())
        {
            Value::Int(hex)
        } else if let Ok(number) = value.parse::<f64>() {
            if number.is_finite() {
                Value::Float(number)
            } else {
                continue;
            }
        } else if value.len() >= 2
            && value.starts_with('"')
            && value.ends_with('"')
            && !value[1..value.len() - 1].contains('"')
        {
            Value::Str(vm.intern_str(&value[1..value.len() - 1]))
        } else if !value.is_empty() {
            Value::Str(vm.intern_str(value))
        } else {
            continue;
        };
        vm.set_global(name, parsed)?;
    }
    Ok(())
}

fn runtime_error(vm: &mut Vm, error: &LuaError) -> ScriptDrawError {
    let message = vm.error_text(error);
    if let Some(api) = message.strip_prefix(UNSUPPORTED_MARKER) {
        return ScriptDrawError::Unsupported(api.to_owned());
    }
    ScriptDrawError::Runtime(message)
}

fn host_error(vm: &mut Vm, message: &str) -> LuaError {
    LuaError(Value::Str(vm.intern_str(message)))
}

fn unsupported_error(vm: &mut Vm, api: &str) -> LuaError {
    let message = format!("{UNSUPPORTED_MARKER}{api}");
    LuaError(Value::Str(vm.intern_str(&message)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw_points_x(quad: &super::ScriptQuad) -> [f64; 4] {
        quad.points.each_ref().map(|point| point[0])
    }

    fn context() -> ScriptDrawContext<'static> {
        ScriptDrawContext {
            options: Default::default(),
            saving: false,
            module_dir: None,
            module_root: None,
            module_encoding: None,
            base: None,
            camera: None,
            pixels: None,
            script_name: "test@sample".to_owned(),
            tracks: &[],
            checks: &[],
            param: None,
            dialog: None,
            frame: 0,
            totalframe: 30,
            fps: 30.0,
            screen: (1920, 1080),
            layer: 1,
            object_id: 7,
        }
    }

    fn evaluate(body: &str) -> Result<ScriptDrawOutput, ScriptDrawError> {
        evaluate_script_draw(body, &context(), &ScriptDrawBudget::default())
    }

    #[test]
    fn text_load_reports_the_host_measured_size_with_its_font_and_timing() {
        use std::cell::RefCell;

        #[derive(Debug, Clone, PartialEq)]
        struct Seen {
            name: String,
            size: f64,
            deco: i64,
            bold: bool,
            text: String,
            speed: f64,
            time: f64,
            align: i64,
        }
        struct Probe {
            calls: RefCell<Vec<Seen>>,
            answer: Option<(i64, i64)>,
        }
        impl ScriptTextMeasure for Probe {
            fn measure(
                &self,
                font: &ScriptFont,
                text: &str,
                speed: f64,
                time: f64,
                align: i64,
            ) -> Option<(i64, i64)> {
                self.calls.borrow_mut().push(Seen {
                    name: font.name.to_string(),
                    size: font.size,
                    deco: font.deco,
                    bold: font.bold,
                    text: text.to_owned(),
                    speed,
                    time,
                    align,
                });
                self.answer
            }
        }

        let probe = Rc::new(Probe {
            calls: RefCell::new(Vec::new()),
            answer: Some((137, 29)),
        });
        let budget = ScriptDrawBudget::default().with_text_measure(probe.clone());
        let body = r#"
            obj.setfont("Test Font", 42, 3, 0xff0000, 0x00ff00, true)
            assert(obj.load("text", "alpha", 2, 1.5, 7))
            assert(obj.w == 137 and obj.h == 29)
            obj.ox = obj.w / 2
            assert(obj.load("text", "beta"))
            assert(obj.w == 137 and obj.h == 29)
            obj.effect('Resize', 'pixels', 1, 'X', 8.5, 'Y', 3.75)
            assert(obj.w == 8 and obj.h == 3)
        "#;
        evaluate_script_draw(body, &context(), &budget).expect("text loads measure");
        let calls = probe.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            Seen {
                name: "Test Font".into(),
                size: 42.0,
                deco: 3,
                bold: true,
                text: "alpha".into(),
                speed: 2.0,
                time: 1.5,
                align: 7,
            }
        );
        assert_eq!(calls[1].speed, 0.0);
        assert_eq!(calls[1].text, "beta");
        assert_eq!(calls[1].deco, 3, "setfont fields survive a second load");

        let failing = ScriptDrawBudget::default().with_text_measure(Rc::new(Probe {
            calls: RefCell::new(Vec::new()),
            answer: None,
        }));
        let output = evaluate_script_draw(
            "assert(obj.load('text', 'x')); obj.ox = obj.w + obj.h",
            &context(),
            &failing,
        )
        .unwrap();
        assert_eq!(
            output.transform.ox, 0.0,
            "unsupported measurement keeps zero size"
        );
    }

    #[test]
    fn interpolation_uses_all_point_components_and_allows_direction_lookahead() {
        let body = r#"
            local f = obj.interpolation
            assert(f('0.25',-1,0,1,2)==0.296875 and f(1.5,-1,0,1,2)==2.25)
            assert(f(0.25,0,7,7,15)==7 and f(0.5,0,0,8,8)==4)
            assert(select('#',f(1,0,1,2,3,4))==1)
            local x,y = f(0.5,0,-3,0,0,4,0,4,0)
            assert(math.abs(x-65/28)<1e-12 and math.abs(y-9/28)<1e-12)
            x,y,z = f(0.5,0,-3,0, 0,0,0, 4,0,0, 4,0,4)
            assert(math.abs(x-109/56)<1e-12 and math.abs(y-9/28)<1e-12 and z==-0.375)
            obj.draw(x,y,z)
        "#;
        let output =
            evaluate_script_animation(body, &context(), &ScriptDrawBudget::default()).unwrap();
        assert_eq!(output.draws[0].transform.oz, -0.375);
        for args in ["1,2,3,4", "0,0,nil,1,2", "0/0,0,1,2,3", "1,0,1,2,1/0"] {
            assert!(matches!(
                evaluate(&format!("obj.interpolation({args})")),
                Err(ScriptDrawError::Runtime(_))
            ));
        }
    }

    #[test]
    fn math_random_uses_a_local_classic_lua_stream_independent_of_obj_rand() {
        let body = r#"
            assert(not _exedit_random and not _exedit_randomseed)
            assert(math.random(0,32766)==41)
            local r = obj.rand(0,100,-1)
            assert(math.random(100)==57 and math.random(-2,2)==-2)
            assert(select('#',math.randomseed('0'))==0)
            assert(math.abs(math.random()-38/32767)<1e-14)
            assert(math.random(0,32766)==7719)
            assert(obj.rand(0,100,-1)==r)
            math.randomseed(30091)
            assert(math.random()==0 and math.random(-4,-4)==-4)
            math.randomseed(1.5)
            assert(math.random(0,32766)==45 and math.random(2.5)==2)
            math.randomseed(-1)
            package.preload.pick = function() return math.random(0,32766) end
            assert(require('pick')==35 and math.random(0,32766)==29739)
        "#;
        evaluate(body).unwrap();
        evaluate(body).unwrap();
        for call in [
            "random(0)",
            "random(5,4)",
            "random(1,2,3)",
            "random(false)",
            "randomseed()",
        ] {
            assert!(
                matches!(
                    evaluate(&format!("math.{call}")),
                    Err(ScriptDrawError::Runtime(_))
                ),
                "{call}"
            );
        }
    }

    #[test]
    fn global_bit_operations_use_signed_words_and_mask_shift_counts() {
        let output = evaluate(
            r#"
            assert(AND(0x1234,0xf00)==0x200 and XOR(-1,0xff)==-256)
            assert(OR(SHIFT(AND(0x1234,255),8),SHIFT(0x1234,-8))==0x3412)
            assert(SHIFT(-3,-1)==-2 and SHIFT(1,31)==-2147483648)
            assert(SHIFT(1,33)==2 and SHIFT(-17,-34)==-5)
            assert(SHIFT(1,-2147483648)==1 and SHIFT('4',-1.5)==1)
            assert(OR(1,2,4)==3 and AND(0xffffffff,255)==0)
            assert(select('#',debug_print('test'))==0 and not print)
        "#,
        )
        .unwrap();
        assert!(output.draws.is_empty());
        for body in ["OR(1)", "AND(true,1)", "SHIFT(1,'x')", "XOR({},1)"] {
            assert!(
                matches!(evaluate(body), Err(ScriptDrawError::Runtime(_))),
                "{body}"
            );
        }
    }

    #[test]
    fn color_globals_convert_packed_channels_and_follow_host_time() {
        evaluate(
            r#"
            local r,g,b = RGB(0x124080ff)
            assert(r==64 and g==128 and b==255)
            assert(RGB(r,g,b)==0x4080ff and RGB('0x40','128',255)==0x4080ff)
            assert(RGB(1.5,2.5,3.6)==0x020204 and RGB(0,0,-1)==-1)
            assert(RGB(1,256,0)==0x010000 and RGB(0,256,0)==0x010000)
            assert(RGB(0,1,2,9)==0x102 and RGB(0x123456,0.5)==0x12)
            local h,s,v = HSV(0x4180ba)
            assert(h==209 and s==65 and v==73)
            assert(HSV(0xff0001)==360 and HSV(0)==0)
            assert(HSV(90,50,50)==0x608040 and HSV(90,100,70)==0x59b200)
            assert(HSV(10,200,100)==0xff0000 and HSV(-30,100,100)==0xff0080)
            for i,col in ipairs({0xff0000,0xffff00,0x00ff00,0x00ffff,0x0000ff,0xff00ff}) do
                assert(HSV((i-1)*60+360,100,100)==col and HSV(HSV(col))==col)
            end
        "#,
        )
        .unwrap();
        for (frame, rgb, hsv) in [
            (0, 0xff0000, 0xff0000),
            (15, 0x807f00, 0x00ffff),
            (29, 0x09f600, 0xff0033),
        ] {
            let ctx = ScriptDrawContext { frame, ..context() };
            let body = format!(
                "obj.frame=2; obj.time=1; obj.totaltime=5; obj.totalframe=11; \
                assert(RGB(255,0,0,0,255,0)=={rgb} and HSV(0,100,100,360,100,100)=={hsv})"
            );
            evaluate_script_animation(&body, &ctx, &ScriptDrawBudget::default()).unwrap();
        }
        for body in ["RGB()", "HSV(false)", "RGB(1,2,'no')", "HSV(0,1,2,3,4,nil)"] {
            assert!(
                matches!(evaluate(body), Err(ScriptDrawError::Runtime(_))),
                "{body}"
            );
        }
    }

    #[test]
    fn a_figure_load_and_draw_produces_one_draw_with_the_snapshot_state() {
        let output = evaluate(
            r#"
            obj.load("figure","円",0xffffff,100)
            obj.ox = 40.5
            obj.rz = 90.0
            obj.zoom = 2.0
            obj.alpha = 0.25
            obj.draw()
            "#,
        )
        .unwrap();
        assert_eq!(output.draws.len(), 1);
        let draw = &output.draws[0];
        assert_eq!(draw.transform.ox, 40.5);
        assert_eq!(draw.transform.rz, 90.0);
        assert_eq!(draw.transform.zoom, 2.0);
        assert_eq!(draw.transform.alpha, 0.25);
        assert_eq!(
            draw.resource,
            Some(ScriptResource::Figure {
                name: "円".into(),
                color: Some(0xffffff),
                size: 100.0,
                line: 0.0,
                round: false,
                aspect: 0.0,
            })
        );
        // The mutation also survives in the final state, for animation callers.
        assert_eq!(output.transform.ox, 40.5);
    }

    #[test]
    fn draw_arguments_override_only_the_snapshot() {
        let output = evaluate(
            r#"
            obj.load("figure","四角形",0,50)
            obj.ox = 100.0
            obj.oy = 100.0
            obj.draw(10, 20, 0, 4.0, 0.5, 0.0, 0.0, 45.0)
            "#,
        )
        .unwrap();
        let draw = &output.draws[0];
        assert_eq!(draw.transform.ox, 10.0);
        assert_eq!(draw.transform.oy, 20.0);
        assert_eq!(draw.transform.zoom, 4.0);
        assert_eq!(draw.transform.alpha, 0.5);
        assert_eq!(draw.transform.rz, 45.0);
        // The obj fields themselves are untouched by the arguments.
        assert_eq!(output.transform.ox, 100.0);
        assert_eq!(output.transform.oy, 100.0);
    }

    #[test]
    fn repeated_draws_keep_order_and_mutations_apply_between_them() {
        let output = evaluate(
            r#"
            obj.load("figure","円",0xffffff,10)
            for i = 0, 2 do
                obj.ox = i * 32
                obj.draw()
            end
            "#,
        )
        .unwrap();
        let positions: Vec<f64> = output.draws.iter().map(|draw| draw.transform.ox).collect();
        assert_eq!(positions, [0.0, 32.0, 64.0]);
    }

    #[test]
    fn a_script_that_loads_without_drawing_still_draws_once() {
        let output = evaluate(
            r#"
            obj.setfont("Meiryo", 50, 3, 0xffffff, 0x000000)
            obj.load("text","こんにちは")
            obj.oy = -12.0
            "#,
        )
        .unwrap();
        assert_eq!(output.draws.len(), 1);
        assert_eq!(output.draws[0].font.size, 50.0);
        assert_eq!(output.draws[0].font.deco, 3);
        assert_eq!(output.draws[0].font.color, Some(0xffffff));
        assert_eq!(output.draws[0].font.outline_color, Some(0x000000));
        assert_eq!(
            output.draws[0].resource,
            Some(ScriptResource::Text {
                text: "こんにちは".into(),
                speed: 0.0,
                time: 0.0,
                align: 4,
            })
        );
    }

    #[test]
    fn a_script_that_never_loads_renders_nothing() {
        let output = evaluate("obj.ox = 5").unwrap();
        assert!(output.draws.is_empty());
    }

    #[test]
    fn tracks_checks_and_param_arrive_as_obj_fields() {
        let context = ScriptDrawContext {
            tracks: &[("track0".to_owned(), 12.5), ("vx".to_owned(), -3.0)],
            checks: &[("check0".to_owned(), true)],
            param: Some("abc=3"),
            frame: 9,
            ..context()
        };
        let output = evaluate_script_draw(
            "assert(obj.track0 == 12.5 and obj.vx == -3.0 and obj.check0 == true and obj.param == 'abc=3'); assert(vx == -3.0)",
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
        assert!(output.draws.is_empty());
    }

    #[test]
    fn filter_objects_report_themselves_through_getinfo() {
        let options = ScriptOptions {
            filter_object: true,
            ..ScriptOptions::default()
        };
        let filter_context = ScriptDrawContext {
            options,
            ..context()
        };
        evaluate_script_draw(
            "assert(obj.getinfo('filter') == true and obj.getinfo('saving') == false)",
            &filter_context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
        evaluate_script_draw(
            "assert(obj.getinfo('filter') == false)",
            &context(),
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn frame_time_and_screen_report_the_context() {
        let context = ScriptDrawContext {
            frame: 9,
            ..context()
        };
        evaluate_script_draw(
            r#"
            assert(getvalue("time")==obj.time)
            assert(obj.frame == 9)
            assert(obj.totalframe == 30)
            assert(math.abs(obj.time - 0.3) < 1e-9)
            assert(math.abs(obj.totaltime - 1.0) < 1e-9)
            assert(obj.screen_w == 1920 and obj.screen_h == 1080)
            assert(obj.framerate == 30.0)
            assert(obj.layer == 1 and obj.num == 1)
            "#,
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn figure_load_reports_pixel_size_with_aspect() {
        evaluate(
            r#"
            obj.load("figure","円",0,100,0,false,0.5)
            assert(obj.w == 100 and obj.h == 200, obj.w .. "," .. obj.h)
            obj.load("figure","円",0,100)
            assert(obj.w == 200 and obj.h == 200)
            obj.load("figure","円",0,100,0,false,-0.25)
            assert(obj.w == 200 and obj.h == 150)
            "#,
        )
        .unwrap();
    }

    #[test]
    fn dst_and_drawtarget_share_the_sized_canvas_and_frame_aliases() {
        for (key, temp, frame) in [
            ("dst", "tmp", "frm"),
            ("drawtarget", "tmp", "framebuffer"),
            ("dst", "tempbuffer", "frm"),
        ] {
            let output = evaluate(&format!(
                "setoption('{key}','{temp}',7,9); load('figure','circle'); draw(); \
                 setoption('{key}','unknown'); draw(); load('tempbuffer'); \
                 assert(obj.w==7 and obj.h==9); setoption('{key}','{frame}'); draw()"
            ))
            .unwrap();
            assert_eq!(output.draws.len(), 3);
            assert_eq!(output.draws[0].target, ScriptDrawTarget::Temp);
            assert_eq!(output.draws[1].target, ScriptDrawTarget::Temp);
            assert_eq!(output.draws[2].target, ScriptDrawTarget::Frame);
            assert!(matches!(
                output.buffer_ops[0].transfer,
                ScriptBufferTransfer::ClearTemp {
                    width: 7,
                    height: 9
                }
            ));
        }
    }

    #[test]
    fn setoption_blend_and_drawtarget_are_recorded_per_draw() {
        let output = evaluate(
            r#"
            obj.load("figure","円",0xffffff,10)
            obj.setoption("blend","add")
            obj.draw()
            obj.setoption("blend","sub")
            obj.setoption("drawtarget","tempbuffer")
            obj.draw()
            "#,
        )
        .unwrap();
        assert_eq!(output.draws[0].blend, ScriptBlend::Add);
        assert_eq!(output.draws[1].blend, ScriptBlend::Subtract);
        assert_eq!(output.draws[1].target, ScriptDrawTarget::Temp);
    }

    #[test]
    fn classic_numbered_blend_modes_are_snapshotted() {
        let output = evaluate("for i=0,9 do setoption('blend',i); draw() end").unwrap();
        assert_eq!(
            output.draws.iter().map(|d| d.blend).collect::<Vec<_>>(),
            [
                ScriptBlend::Normal,
                ScriptBlend::Add,
                ScriptBlend::Subtract,
                ScriptBlend::Multiply,
                ScriptBlend::Screen,
                ScriptBlend::Overlay,
                ScriptBlend::Lighten,
                ScriptBlend::Darken,
                ScriptBlend::Luma,
                ScriptBlend::ColorDifference,
            ]
        );
        assert!(matches!(
            evaluate("setoption('blend',10)"),
            Err(ScriptDrawError::Unsupported(_))
        ));
    }

    #[test]
    fn classic_blend_takes_numeric_strings_and_ignores_unreadable_values() {
        let output = evaluate(
            r#"
            setoption('blend','add'); draw()
            setoption('blend',nil); draw()
            setoption('blend',{}); draw()
            setoption('blend',true); draw()
            setoption('blend','3'); draw()
            setoption('blend',1.9); draw()
            setoption('blend',-5); draw()
            setoption('blend'); draw()
            setoption('blend',9); draw()
            "#,
        )
        .unwrap();
        assert_eq!(
            output.draws.iter().map(|d| d.blend).collect::<Vec<_>>(),
            [
                // nil, table and boolean leave the previous mode in place.
                ScriptBlend::Add,
                ScriptBlend::Add,
                ScriptBlend::Add,
                ScriptBlend::Add,
                // A numeric string is a number, fractions truncate, and the
                // stored four bits clamp a negative mode to normal.
                ScriptBlend::Multiply,
                ScriptBlend::Add,
                ScriptBlend::Normal,
                // A missing value selects normal outright.
                ScriptBlend::Normal,
                ScriptBlend::ColorDifference,
            ]
        );
        // Classic clamps above the stored range to 15, which has no blend yet.
        assert!(matches!(
            evaluate("setoption('blend',99)"),
            Err(ScriptDrawError::Unsupported(_))
        ));
    }

    #[test]
    fn unreadable_effect_values_become_zero_instead_of_failing() {
        // Classic converts every `obj.effect` value with lua_tonumber, so a
        // missing dialog variable or an unset global is zero rather than an
        // error that aborts the whole script.
        let output = evaluate(
            r#"
            load('figure','circle',0,10)
            effect('渐变','强度',amount,'color',color)
            effect('模糊','范围',nil)
            "#,
        )
        .unwrap();
        let Some(ScriptBufferTransfer::FilterObject(ScriptFilter::Gradient(g))) =
            output.buffer_ops.iter().map(|op| &op.transfer).find(|t| {
                matches!(
                    t,
                    ScriptBufferTransfer::FilterObject(ScriptFilter::Gradient(_))
                )
            })
        else {
            panic!("expected a gradient: {:?}", output.buffer_ops);
        };
        // A zero strength still leaves the image untouched, and an unset colour
        // is black rather than an invented default. The second stop keeps the
        // filter's own default because the script never named it.
        assert_eq!(g.strength, 0.0);
        assert_eq!(g.colors, [0, 0xffffff]);
    }

    #[test]
    fn other_options_are_recorded_without_failing() {
        let output = evaluate(
            r#"
            obj.load("figure","円",0xffffff,10)
            obj.setoption("billboard",true)
            obj.setoption("shadow",1)
            obj.draw()
            "#,
        )
        .unwrap();
        assert_eq!(output.draws.len(), 1);
        assert_eq!(output.options.len(), 2);
        assert_eq!(output.options[0].0.as_ref(), "billboard");
        assert_eq!(output.options[0].1, ScriptEffectValue::Bool(true));
    }

    #[test]
    fn antialias_is_a_per_draw_flag_that_starts_on() {
        // Classic keeps one flag on the object: zero clears it, any other value
        // sets it, and each draw snapshots the state it was issued under.
        let output = evaluate(
            r#"
            load('figure','circle',0xffffff,10); draw()
            setoption('antialias',0); draw()
            setoption('antialias',1); draw()
            setoption('antialias','0'); draw()
            setoption('antialias'); draw()
            setoption('antialias',2); draw()
            setoption('antialias',0.1); draw()
            setoption('antialias',0.9); draw()
            "#,
        )
        .unwrap();
        assert_eq!(
            output.draws.iter().map(|d| d.antialias).collect::<Vec<_>>(),
            [true, false, true, false, false, true, false, false]
        );
    }

    #[test]
    fn culling_is_a_per_draw_flag_that_starts_off() {
        // Bit 0x800 of the object flags: zero shows both faces, anything else
        // culls the back one, and each draw keeps the state it was issued in.
        let output = evaluate(
            r#"
            load('figure','circle',0xffffff,10); draw()
            setoption('culling',1); draw()
            setoption('culling',0); draw()
            setoption('culling','2'); draw()
            setoption('culling'); draw()
            setoption('culling',0.1); draw()
            "#,
        )
        .unwrap();
        assert_eq!(
            output.draws.iter().map(|d| d.culling).collect::<Vec<_>>(),
            [false, true, false, true, false, false]
        );
    }

    #[test]
    fn blur_uses_tenths_of_percent_and_updates_both_script_sizes() {
        let body = "effect('模糊','范围',1500,'长宽比',-45.6,'发光强度',100); effect('Blur','fixed',true); obj.ox=obj.w; obj.oy=obj.h";
        let output =
            evaluate_script_animation_with_size(body, &context(), &Default::default(), (10, 15))
                .unwrap();
        assert_eq!((output.transform.ox, output.transform.oy), (1098.0, 2015.0));
        let output = evaluate(&format!("load('figure','circle',0,10);{body}; draw()")).unwrap();
        let t = &output.draws[0].transform;
        assert_eq!((t.ox, t.oy), (1108.0, 2020.0));
    }

    #[test]
    fn mosaic_uses_integer_sizes_and_skips_degenerate_blocks() {
        let script = "effect('马赛克'); effect('モザイク','サイズ',2.5,'タイル風',1); \
                      effect('Mosaic','size',2001,'tile',0.5); \
                      effect('马赛克','大小',3.5,'瓷砖风格',true)";
        let output = evaluate_script_animation(script, &context(), &Default::default()).unwrap();
        assert_eq!(
            output.effects,
            [(12, false), (2, true), (2000, false), (4, true)].map(|(size, tile)| {
                ScriptEffectCall::LayerFilter(ScriptFilter::Mosaic { size, tile })
            })
        );
        let output = evaluate("load('figure','square',0,8); effect('马赛克','大小',0/0); \
            effect('Mosaic','size',1/0); effect('モザイク','サイズ',-1); effect('Mosaic','size',1,'tile',1)").unwrap();
        assert!(output.buffer_ops.is_empty());
        assert!(evaluate("load('figure','square',0,8); effect('Mosaic','tile',0/0)").is_err());
    }

    #[test]
    fn unregistered_cn_light_leaves_the_object_and_effect_stack_untouched() {
        let setup = "load('figure','square',0xffffff,8); obj.ox=3; effect('反转','色相反转',1);";
        let finish = "effect('模糊','范围',2); draw()";
        let output = evaluate(&format!(
            "{setup} effect('放射光','强度',200); effect('放射光','ignored',nil); {finish}"
        ))
        .unwrap();
        assert_eq!(output, evaluate(&format!("{setup} {finish}")).unwrap());
        assert!(matches!(
            evaluate("for i=1,1025 do effect('放射光') end"),
            Err(ScriptDrawError::Runtime(message)) if message.contains("effect limit")
        ));
    }

    #[test]
    fn emission_projects_once_per_object_and_keeps_fixed_transforms_live() {
        let output = evaluate("load('figure','square',0xffffff,8); obj.ox=3; obj.cy=-1; obj.zoom=2; obj.alpha=0.5; \
            effect('发光','强度',0.09); assert(obj.w==16 and obj.ox==3); \
            effect('発光','サイズ固定',1,'強さ',69.79,'拡散',554.5,'しきい値',44.09,'拡散速度',5.5,'color',0xaabbcc,'no_color',0); \
            assert(obj.w==16 and obj.h==16 and obj.alpha==0.5 and obj.zoom==2); \
            effect('Emission'); assert(obj.w==1920 and obj.h==1080 and obj.ox==0); \
            obj.ox=5; effect('发光','扩散',0,'强度',999,'阈值',-1,'扩散速度',99); assert(obj.ox==5); \
            load('figure','square',0,2); effect('Emission'); assert(obj.w==1920 and obj.ox==0)").unwrap();
        let mut lights = Vec::new();
        let mut projections = Vec::new();
        for op in output.buffer_ops {
            match op.transfer {
                ScriptBufferTransfer::ProjectObject(t) => projections.push(t),
                ScriptBufferTransfer::FilterObject(ScriptFilter::Glow(g)) => lights.push(g),
                _ => (),
            }
        }
        assert_eq!(projections.len(), 2);
        assert_eq!(
            projections[0],
            ScriptTransform {
                ox: 3.0,
                cy: -1.0,
                zoom: 2.0,
                alpha: 0.5,
                ..Default::default()
            }
        );
        assert_eq!(projections[1].ox, 5.0);
        use crate::exo::ScriptGlow;
        assert_eq!(
            lights,
            [
                ScriptGlow {
                    intensity: 697,
                    radius: 554,
                    threshold: 440,
                    speed: 6,
                    color: 0xaabbcc,
                    no_color: false,
                    fixed: true
                },
                ScriptGlow::default(),
                ScriptGlow {
                    intensity: 2000,
                    radius: 10,
                    threshold: 0,
                    speed: 60,
                    ..Default::default()
                },
                ScriptGlow::default(),
            ]
        );
        assert!(matches!(
            evaluate_script_animation("effect('发光')", &context(), &Default::default()),
            Err(ScriptDrawError::NeedsPixels { .. })
        ));
        for body in ["effect('グロー')", "effect('辉光')", "effect('Glow')"] {
            assert!(
                matches!(evaluate(body), Err(ScriptDrawError::Unsupported(ref api)) if api.contains("effect")),
                "{body}"
            );
        }
    }

    #[test]
    fn localized_emission_and_glow_are_distinct_filters() {
        use crate::exo::{ScriptFilter, ScriptGlow};
        for name in ["发光", "発光", "Emission"] {
            let output = evaluate(&format!(
                "load('figure','square',0xffffff,8); effect('{name}','扩散度',10,'强度',40)"
            ))
            .unwrap();
            let Some(ScriptBufferTransfer::FilterObject(ScriptFilter::Glow(g))) =
                output.buffer_ops.last().map(|op| &op.transfer)
            else {
                panic!("{name} did not emit emission: {:?}", output.buffer_ops);
            };
            assert_eq!(
                *g,
                ScriptGlow {
                    radius: 10,
                    intensity: 400,
                    ..Default::default()
                }
            );
        }
        for name in ["辉光", "グロー", "Glow"] {
            assert!(
                matches!(evaluate(&format!("load('figure','square',0,8); effect('{name}')")), Err(ScriptDrawError::Unsupported(ref api)) if api.contains("effect")),
                "{name} must not be approximated by emission"
            );
        }
    }

    #[test]
    fn radial_blur_grows_away_from_the_centre_and_trims_larger_margins_first() {
        let body = "load('figure','square',0,8); obj.screen_w=100; obj.cx=2; obj.cy=-1; \
             effect('放射模糊','范围',0.09); assert(obj.w==16 and obj.h==16); \
             effect('放射ブラー','範囲',50.09,'X',3.5,'Y',-2.5); \
             assert(obj.w==32 and obj.h==32 and obj.cx==6 and obj.cy==-3); \
             effect('Radial blur','strength',99,'x',-3000,'y',3000,'fixed',true); \
             assert(obj.w==32 and obj.h==32 and obj.cx==6 and obj.cy==-3)";
        let out = evaluate(body).unwrap();
        assert_eq!(out.buffer_ops.len(), 3);
        let ScriptBufferTransfer::FilterObject(ScriptFilter::RadialBlur(r)) =
            out.buffer_ops[2].transfer
        else {
            panic!("missing radial blur")
        };
        assert_eq!(
            (r.strength, r.center, r.screen),
            (750, [-2000, 2000], [1920, 1080])
        );
        let mut r = crate::exo::ScriptRadialBlur {
            fixed: false,
            screen: [3, 4],
            ..r
        };
        assert_eq!(r.margins(16, 12), [(0, 19), (16, 0)]);
        r.center = [0, 0];
        assert_eq!(r.margins(16, 12), [(10, 9), (8, 8)]);
        assert_eq!(r.margins(8189, 8192), [(2, 1), (0, 0)]);
        assert_eq!(r.margins(0, 12), [(0, 0); 2]);
        assert!(matches!(
            evaluate_script_animation("effect('放射模糊')", &context(), &Default::default()),
            Err(ScriptDrawError::NeedsPixels { .. })
        ));
    }

    #[test]
    fn directional_blur_expands_both_axes_unless_fixed() {
        let body = "effect('方向模糊','范围',3,'角度',90); effect('方向ブラー','サイズ固定',1); obj.ox=obj.w; obj.oy=obj.h";
        let output =
            evaluate_script_animation_with_size(body, &context(), &Default::default(), (10, 15))
                .unwrap();
        assert_eq!((output.transform.ox, output.transform.oy), (16.0, 21.0));
        let output = evaluate(&format!("load('figure','circle',0,10); {body}; draw()")).unwrap();
        let t = &output.draws[0].transform;
        // Figure size is a radius; the loaded sprite is 20 by 20.
        assert_eq!((t.ox, t.oy), (26.0, 26.0));
    }

    #[test]
    fn image_loop_uses_host_frames_and_fits_whole_tiles_with_zoom_compensation() {
        let output = evaluate_script_draw(
            "load('figure','square',0,4); obj.frame=900; effect('Image loop'); \
             assert(obj.w==8 and obj.h==8); \
             effect('图像拼贴','横向数',2.9,'纵向数',0,'速度X',1.5,'速度Y',-0.5,'物件独立',0); \
             assert(obj.w==16 and obj.h==8 and obj.zoom==1); \
             effect('画像ループ','横回数',4,'縦回数',5,'speedX',-1001); \
             assert(obj.w==64 and obj.h==40 and obj.cx==0 and obj.cy==0)",
            &ScriptDrawContext {
                frame: 3,
                ..context()
            },
            &ScriptDrawBudget::default(),
        )
        .unwrap();
        assert_eq!(output.buffer_ops.len(), 4);
        for (op, (count, offset)) in output.buffer_ops[1..].iter().zip([
            ([1, 1], [0, 0]),
            ([2, 1], [4, -1]),
            ([4, 5], [-3000, 0]),
        ]) {
            assert_eq!(
                op.transfer,
                ScriptBufferTransfer::FilterObject(ScriptFilter::ImageLoop { count, offset })
            );
        }
        evaluate("load('figure','circle',0,32); obj.zoom=0.5; effect('图像拼贴','横向数',401); assert(obj.w==8000 and obj.h==20 and obj.zoom==104857/65536)").unwrap();
        let filter = ScriptFilter::ImageLoop {
            count: [2, 400],
            offset: [0, 0],
        };
        assert_eq!(filter.dimensions(150, 100), (60, 8000));
        assert_eq!(filter.dimensions(1, 300), (2, 8000));
        assert_eq!(filter.dimensions(0, 100), (0, 0));
        assert!(matches!(
            evaluate("load('figure','circle'); effect('图像拼贴','物件独立',1)"),
            Err(ScriptDrawError::Unsupported(_))
        ));
    }

    #[test]
    fn mirror_uses_the_adjusted_edge_and_optional_center_compensation() {
        let output = evaluate(
            "load('figure','square',0,4); effect('镜像','界限调整',-2); \
             assert(obj.w==8 and obj.h==12 and obj.cy==-2 and obj.cx==0); \
             effect('ミラー','type',2,'境界調整',1); \
             assert(obj.w==18 and obj.h==12 and obj.cx==5 and obj.cy==-2); \
             effect('镜像','type',0,'中心点实时变化',1,'淡化',501,'透明度',32.5); \
             assert(obj.w==18 and obj.h==24 and obj.cx==5 and obj.cy==-2)",
        )
        .unwrap();
        assert!(matches!(
            output.buffer_ops.last().unwrap().transfer,
            ScriptBufferTransfer::FilterObject(ScriptFilter::Mirror {
                direction: 0,
                move_center: true,
                transparency: 325,
                fade: 5000,
                ..
            })
        ));
        evaluate("load('figure','square',0,2); effect('Mirror','boundary',-4); assert(obj.w==0 and obj.h==0 and obj.cy==0)").unwrap();
        evaluate("load('figure','square',0,2000); effect('Mirror','boundary',2000); assert(obj.h==8192 and obj.cy==-2096)").unwrap();
        evaluate("load('figure','square',0,2500); effect('Mirror','boundary',-2000); assert(obj.h==5000 and obj.cy==0)").unwrap();
    }

    #[test]
    fn diagonal_clip_converts_integer_and_scaled_tracks_before_clamping() {
        let script = "effect('斜向裁剪'); \
            effect('斜めクリッピング','中心X',2.5,'中心Y',-3.5,'角度',-36.89,'幅',-1.5,'ぼかし',0.5); \
            effect('Diagonal clipping','centerX',0/0,'centerY',1/0,'angle',0/0,'width',1/0,'blur',-1/0); \
            effect('斜向裁剪','中心X',2001,'中心Y',-2001,'角度',3601,'宽',2001,'模糊',2001)";
        let output = evaluate_script_animation(script, &context(), &Default::default()).unwrap();
        assert_eq!(
            output.effects,
            [
                ([0.0, 0.0], 0.0, 0.0, 1.0),
                ([2.0, -4.0], -36.8, -2.0, 0.0),
                ([-2000.0; 2], 0.0, -2000.0, 0.0),
                ([2000.0, -2000.0], 3600.0, 2000.0, 2000.0),
            ]
            .map(
                |(center, angle, width, blur)| ScriptEffectCall::LayerFilter(
                    ScriptFilter::DiagonalClip {
                        center,
                        angle,
                        width,
                        blur
                    }
                )
            )
        );
        for bad in ["effect('斜向裁剪','unknown',0/0)", "effect('振动','X',0/0)"] {
            assert!(evaluate_script_animation(bad, &context(), &Default::default()).is_err());
        }
    }

    #[test]
    fn only_reads_of_unknown_animation_bounds_request_the_decoded_object() {
        let ctx = context();
        let plan = |body| evaluate_script_animation(body, &ctx, &Default::default());
        let diagonal =
            "effect('斜向裁剪','角度',math.deg(math.atan(obj.h/obj.w)),'宽',0,'中心X',0,'中心Y',0)";
        for body in [
            diagonal,
            "local k='w'; obj.ox=obj[k]",
            "effect('Blur','size',2); obj.oy=obj.h",
        ] {
            assert!(
                matches!(
                    plan(body),
                    Err(ScriptDrawError::NeedsPixels { resource: None, .. })
                ),
                "{body}"
            );
        }
        plan("assert(obj.missing==nil); if false then obj.ox=obj.w end; effect('Blur','size',2)")
            .unwrap();
        plan(
            "obj.w=5; assert(obj.w==5); load('figure','square',0,2); assert(obj.w==4 and obj.h==4)",
        )
        .unwrap();
        evaluate("assert(obj.w==0 and obj.h==0)").unwrap();
        let empty =
            evaluate_script_animation_with_size(diagonal, &ctx, &Default::default(), (0, 0))
                .unwrap();
        assert!(empty.effects.is_empty() && empty.buffer_ops.is_empty());
        let known =
            evaluate_script_animation_with_size(diagonal, &ctx, &Default::default(), (8, 6))
                .unwrap();
        assert!(matches!(
            known.effects.as_slice(),
            [ScriptEffectCall::LayerFilter(ScriptFilter::DiagonalClip {
                angle: 36.8,
                ..
            })]
        ));
    }

    #[test]
    fn resize_rounds_each_percentage_and_truncates_pixel_tracks() {
        let output = evaluate(
            "load('figure','circle',0,5); effect('尺寸调整','缩放率',50); assert(obj.w==5 and obj.h==5); \
             effect('リサイズ','拡大率',50,'X',200,'Y',100); assert(obj.w==6 and obj.h==3); \
             effect('Resize','scale',10,'pixels',1,'Y',3.75,'X',8.5,'nearest',true); assert(obj.w==8 and obj.h==3)",
        ).unwrap();
        assert!(matches!(
            output.buffer_ops.last().unwrap().transfer,
            ScriptBufferTransfer::FilterObject(ScriptFilter::Resize {
                nearest: true,
                pixels: true,
                ..
            })
        ));
        for body in ["effect('尺寸调整','X',50)", "effect('裁剪遮罩','上',2)"] {
            assert!(matches!(
                evaluate_script_animation(body, &context(), &Default::default()),
                Err(ScriptDrawError::NeedsPixels { resource: None, .. })
            ));
        }
    }

    #[test]
    fn vibration_moves_draws_and_animation_offsets_without_filtering_pixels() {
        let ctx = ScriptDrawContext {
            frame: 3,
            ..context()
        };
        let body = "obj.ox=-0.1; obj.oz=2; obj.index=9; obj.frame=9; obj.time=1; obj.w=0; \
                    effect('振动','X',3.5,'Y',-2.5,'Z','600','周期',6,'强度随机变化',0)";
        let output = evaluate_script_animation(body, &ctx, &Default::default()).unwrap();
        let t = output.transform;
        assert_eq!([t.ox, t.oy, t.oz], [4.0 - 409.0 / 4096.0, -2.0, 502.0]);
        assert!(
            output.effects.is_empty() && output.buffer_ops.is_empty() && output.draws.is_empty()
        );
        let empty =
            evaluate_script_animation_with_size(body, &ctx, &Default::default(), (0, 0)).unwrap();
        assert_eq!(empty.transform.ox, -0.1);
        let failed =
            "assert(not load('figure','background',0,0)); obj.w=1; obj.h=1; effect('振动')";
        assert_eq!(
            evaluate_script_animation(failed, &context(), &Default::default())
                .unwrap()
                .transform,
            ScriptTransform::default()
        );
        let output = evaluate_script_draw(
            "load('figure','square',0,4); draw(); \
             effect('振動','X',11,'Y',-5,'Z',3,'周期',6,'复杂振动',true); draw(); \
             effect('Vibration','x',11,'y',-5,'z',3,'period',6,'反复振动',1); draw()",
            &ctx,
            &Default::default(),
        )
        .unwrap();
        assert!(output.effects.is_empty() && output.buffer_ops.is_empty());
        let xyz = |i: usize| {
            let t = output.draws[i].transform;
            [t.ox, t.oy, t.oz].map(|v| v * 4096.0)
        };
        assert_eq!(xyz(0), [0.0; 3]);
        assert_eq!(xyz(1), [2095.0, -14474.0, 9227.0]);
        assert_eq!(xyz(2), [7606.0, -29354.0, 18767.0]);
        assert!(
            matches!(evaluate("for i=1,1025 do effect('振动') end"), Err(ScriptDrawError::Runtime(message)) if message.contains("effect limit"))
        );
    }

    #[test]
    fn raster_tracks_use_host_time_and_expand_only_the_displacement_axis() {
        let output = evaluate_script_draw(
            "load('figure','square',0,5); obj.cx=1; obj.cy=-2; obj.time=7; obj.frame=50; \
             effect('光栅','宽度',-1); effect('光栅','高度',0); assert(obj.w==10 and obj.h==10); \
             effect('光栅','宽度',4.5,'高度',9.5,'周期',-1.125,'垂直光栅',true,'随机振幅',1); \
             assert(obj.w==10 and obj.h==18 and obj.cx==1 and obj.cy==-2); \
             effect('ラスター','幅',3000,'高さ',99,'周期',50); assert(obj.w==4010 and obj.h==18)",
            &ScriptDrawContext {
                frame: 15,
                ..context()
            },
            &Default::default(),
        )
        .unwrap();
        assert_eq!(output.buffer_ops.len(), 3);
        let filter = ScriptFilter::Raster {
            width: 4,
            height: 10,
            speed: -112,
            time: 0.5,
            vertical: true,
            random: true,
        };
        assert_eq!(
            output.buffer_ops[1].transfer,
            ScriptBufferTransfer::FilterObject(filter)
        );
        assert_eq!(filter.dimensions(5, 8185), (5, 8191));
        assert_eq!(filter.dimensions(0, 5), (0, 5));
        assert!(matches!(
            output.buffer_ops[2].transfer,
            ScriptBufferTransfer::FilterObject(ScriptFilter::Raster {
                speed: 4000,
                width: 2000,
                ..
            })
        ));
        assert!(matches!(
            evaluate_script_animation("effect('Raster')", &context(), &Default::default()),
            Err(ScriptDrawError::NeedsPixels { resource: None, .. })
        ));
    }

    #[test]
    fn polar_transform_resets_the_xy_pivot_and_truncates_before_scaling() {
        let output = evaluate(
            "load('figure','square',0,5); obj.cx=1; obj.cy=-3; obj.cz=5; \
             effect('極座標変換','中心径',2.5,'拡大率',150,'回転',-45.5,'渦巻き',1.25); \
             assert(obj.w==22 and obj.h==22 and obj.cx==0 and obj.cy==0 and obj.cz==5); \
             effect('极坐标变换','缩放率',999,'漩涡',-50,'中心径',3000,'旋转',4100); \
             assert(obj.w==4224 and obj.h==4224); \
             effect('Polar transform','scale',800); assert(obj.w==8192 and obj.h==8192)",
        )
        .unwrap();
        let filters: Vec<_> = output
            .buffer_ops
            .iter()
            .filter_map(|op| match op.transfer {
                ScriptBufferTransfer::FilterObject(filter) => Some(filter),
                _ => None,
            })
            .collect();
        assert_eq!(
            filters,
            [
                ScriptFilter::Polar {
                    inner: 2,
                    scale: 1500,
                    angle: -455,
                    spiral: 125
                },
                ScriptFilter::Polar {
                    inner: 2000,
                    scale: 8000,
                    angle: 36000,
                    spiral: -800
                },
                ScriptFilter::Polar {
                    inner: 0,
                    scale: 8000,
                    angle: 0,
                    spiral: 0
                },
            ]
        );
    }

    #[test]
    fn edge_detection_scales_gain_and_signed_threshold_independently() {
        let output = evaluate(
            "load('figure','纯色'); effect('提取边缘'); \
             effect('提取边缘','强度',150.09,'阀值',-12.5,'提取亮度边缘',false,'提取透明度边缘',true,'color',0x80ff00); \
             effect('エッジ抽出','強さ',1111,'しきい値',200,'輝度エッジ',0,'色',0xff00ff)",
        ).unwrap();
        assert_eq!(output.buffer_ops.len(), 4);
        for (op, (gain, threshold, luma, alpha, color)) in output.buffer_ops[1..].iter().zip([
            (4096, 0, true, false, 0xffffff),
            (6144, -512, false, true, 0x80ff00),
            (40960, 4096, false, false, 0xff00ff),
        ]) {
            assert_eq!(
                op.transfer,
                ScriptBufferTransfer::FilterObject(ScriptFilter::EdgeDetection {
                    gain,
                    threshold,
                    luma,
                    alpha,
                    color
                })
            );
        }
    }

    #[test]
    fn bevel_uses_hundredths_for_height_and_tenths_for_the_light_angle() {
        let output = evaluate(
            "load('figure','纯色'); effect('边缘斜面'); \
             effect('凸エッジ','幅',2.6,'高さ',1.259,'角度',35.99); \
             effect('Bevel','width',120,'height',9,'angle',-450); effect('边缘斜面','宽',0)",
        )
        .unwrap();
        assert_eq!(output.buffer_ops.len(), 4);
        for (op, (width, height, angle)) in
            output.buffer_ops[1..]
                .iter()
                .zip([(4, 100, -450), (3, 125, 359), (100, 300, -3600)])
        {
            assert_eq!(
                op.transfer,
                ScriptBufferTransfer::FilterObject(ScriptFilter::Bevel {
                    width,
                    height,
                    angle
                })
            );
        }
    }

    #[test]
    fn sharpen_quantizes_strength_and_skips_empty_passes() {
        let output = evaluate(
            "load('figure','square',0,5); effect('锐化'); \
             effect('シャープ','強さ',60.09,'範囲',4.5); effect('Sharpen','strength',900,'range',222); \
             effect('锐化','强度',0.09); effect('锐化','范围',0); assert(obj.w==10 and obj.h==10)",
        ).unwrap();
        assert_eq!(output.buffer_ops.len(), 4);
        for (op, (strength, radius)) in
            output.buffer_ops[1..]
                .iter()
                .zip([(500, 5), (600, 4), (8000, 100)])
        {
            assert_eq!(
                op.transfer,
                ScriptBufferTransfer::FilterObject(ScriptFilter::Sharpen { strength, radius })
            );
        }
        assert!(matches!(
            evaluate_script_animation("effect('锐化')", &context(), &Default::default()),
            Err(ScriptDrawError::NeedsPixels { resource: None, .. })
        ));
    }

    #[test]
    fn noise_scales_spatial_and_evolution_tracks_before_sampling() {
        use crate::exo::ScriptNoise;
        let output = evaluate_script_draw(
            "load('figure','square',0,5); effect('Noise'); \
             effect('噪波','强度',110,'周期X',0.01,'周期Y',0,'速度X',-0.99,'速度Y',0.1,'变化速度',0.19,'阈值',100,'type',3,'seed',-1,'mode',1); \
             effect('ノイズ','強さ',220,'変化速度',1,'しきい値',50,'周期Y',200); assert(obj.w==10 and obj.h==10)",
            &ScriptDrawContext { frame: 3, ..context() }, &Default::default(),
        ).unwrap();
        assert_eq!(output.buffer_ops.len(), 4);
        let expected = [
            ScriptNoise::default(),
            ScriptNoise {
                kind: 3,
                luma: true,
                seed: -1,
                offset: [-691, 76, 7],
                step: [2, 0],
                strength: 4505,
                threshold: 4095,
            },
            ScriptNoise {
                offset: [0, 0, 76],
                step: [256, 25600],
                strength: 8192,
                threshold: 2048,
                ..Default::default()
            },
        ];
        for (op, n) in output.buffer_ops[1..].iter().zip(expected) {
            assert_eq!(
                op.transfer,
                ScriptBufferTransfer::FilterObject(ScriptFilter::Noise(n))
            );
        }
        assert!(matches!(
            evaluate_script_animation("effect('噪波')", &context(), &Default::default()),
            Err(ScriptDrawError::NeedsPixels { resource: None, .. })
        ));
        evaluate_script_animation("effect('噪波','强度',0)", &context(), &Default::default())
            .unwrap();
        for key in ["type", "mode"] {
            assert!(matches!(
                evaluate(&format!(
                    "load('figure','square',0,5); effect('Noise','{key}',6)"
                )),
                Err(ScriptDrawError::Unsupported(_))
            ));
        }
    }

    #[test]
    fn masks_quantize_tracks_and_only_drop_the_object_for_empty_positive_masks() {
        use crate::exo::ScriptMask;
        let output = evaluate(
            "load('figure','square',0,5); obj.cx=2; effect('Mask'); \
             effect('遮罩','type',1,'横纵比',-50.09,'大小',8.5,'X',3.19,'Y',-5.99,'旋转',-45.129, '模糊',5.5,'遮罩反转',true); \
             effect('マスク','サイズ',0,'マスクの反転',1); assert(obj.w==10 and obj.h==10 and obj.cx==2); \
             effect('マスク','縦横比',100); assert(obj.w==0 and obj.h==0)",
        ).unwrap();
        assert_eq!(output.buffer_ops.len(), 4);
        let mask = ScriptMask {
            kind: 1,
            center: [31, -59],
            angle: -4512,
            size: 8,
            aspect: -500,
            blur: 6,
            invert: true,
            fit: false,
        };
        assert_eq!(mask.figure_size(), [8, 4]);
        for (op, expected) in output.buffer_ops[1..]
            .iter()
            .zip([ScriptMask::default(), mask])
        {
            assert_eq!(
                op.transfer,
                ScriptBufferTransfer::FilterObject(ScriptFilter::Mask(expected))
            );
        }
        assert!(matches!(
            evaluate_script_animation("effect('遮罩')", &context(), &Default::default()),
            Err(ScriptDrawError::NeedsPixels { resource: None, .. })
        ));
        assert!(
            evaluate("load('figure','square',0,5); effect('遮罩','name','*tempbuffer')").is_err()
        );
    }

    #[test]
    fn border_expands_symmetrically_with_integer_tracks_and_a_solid_color() {
        let output = evaluate(
            "load('figure','square',0,2); obj.cx=2; obj.cy=3; effect('Border'); \
             assert(obj.w==10 and obj.h==10 and obj.cx==2 and obj.cy==3); \
             effect('描边','大小',0.5); effect('描边','大小',0.51,'模糊',105,'颜色',0x12abcd); \
             assert(obj.w==12 and obj.h==12); effect('縁取り','サイズ',510,'ぼかし',-1,'色',0xff0011); \
             assert(obj.w==1012 and obj.h==1012)",
        ).unwrap();
        assert_eq!(output.buffer_ops.len(), 4);
        for (op, (radius, blur, color)) in
            output.buffer_ops[1..]
                .iter()
                .zip([(3, 10, 0), (1, 100, 0x12abcd), (500, 0, 0xff0011)])
        {
            let filter = ScriptFilter::Border {
                radius,
                blur,
                color,
            };
            assert_eq!(op.transfer, ScriptBufferTransfer::FilterObject(filter));
            assert_eq!(filter.dimensions(8188, 2), (8190, 4));
        }
        assert!(matches!(
            evaluate("load('figure','square',0,4); effect('描边','file','texture.png')"),
            Err(ScriptDrawError::Unsupported(_)) | Err(ScriptDrawError::Runtime(_))
        ));
    }

    #[test]
    fn border_blur_uses_classic_track_limits_and_does_not_grow_the_image() {
        let output = evaluate(
            "load('figure','square',0,5); effect('边缘模糊'); \
             effect('境界ぼかし','範囲',2.5,'縦横比',-25.5,'透明度の境界をぼかす',1); \
             effect('Border blur','size',3000,'aspect',105,'blur_alpha',true); \
             effect('边缘模糊','范围',0); assert(obj.w==10 and obj.h==10)",
        )
        .unwrap();
        assert_eq!(output.buffer_ops.len(), 4);
        for (op, (radius, aspect, alpha)) in
            output.buffer_ops[1..]
                .iter()
                .zip([(5, 0, false), (2, -255, true), (2000, 1000, true)])
        {
            assert_eq!(
                op.transfer,
                ScriptBufferTransfer::FilterObject(ScriptFilter::BorderBlur {
                    radius,
                    aspect,
                    alpha
                })
            );
        }
        assert_eq!(ScriptFilter::border_radii(2000, -250, 4000, 33), (1500, 16));
    }

    #[test]
    fn quoted_effect_values_and_blank_slots_match_numeric_calls() {
        let quoted = "effect('单色化','强度','37.5','保持亮度','0','color','0xff8021'); \
                      effect('RGB分离','偏移度','3','',nil,'角度','90','',0)";
        let numeric = "effect('单色化','强度',37.5,'保持亮度',0,'color',0xff8021); \
                       effect('RGB分离','偏移度',3,'角度',90)";
        let animation = |body| {
            evaluate_script_animation(body, &context(), &ScriptDrawBudget::default()).unwrap()
        };
        let output = animation(quoted);
        assert_eq!(output, animation(numeric));
        assert_eq!(
            output.effects[0],
            ScriptEffectCall::LayerFilter(ScriptFilter::Monochrome {
                strength: 0.375,
                preserve_luma: false,
                color: 0xff8021,
            })
        );
        let image = |body| evaluate(&format!("load('figure','circle',0,8); {body}")).unwrap();
        assert_eq!(image(quoted), image(numeric));
    }

    #[test]
    fn named_filters_need_a_resource_and_valid_parameters() {
        let output = evaluate("obj.effect()").unwrap();
        assert_eq!(output.effects, [ScriptEffectCall::ContinueStack]);
        assert!(matches!(evaluate("obj.effect('ぼかし','範囲',8); draw()"),
            Err(ScriptDrawError::Unsupported(name)) if name.contains("ぼかし")));
        for call in [
            "effect('missing')",
            "effect('Blur','unknown',1)",
            "effect('Blur','size')",
            "effect('Blur','size',0/0)",
            "effect('Blur','size','1e500')",
            "effect('RGB分离','',0,'unknown','3')",
            "effect('反转','unknown',1)",
            "effect('镜像','type',4)",
            "effect('Mirror','type',-1)",
            "effect('渐变','blend',13)",
            "effect('渐变','type',2)",
            "effect('渐变','blend',0.5)",
            "effect('亮度键','type',4)",
            "effect('亮度键','type',1.5)",
            "effect('RGB分离','type',6)",
            "effect('RGB分离','type',-1)",
            "for i=1,1025 do effect('モザイク') end",
        ] {
            assert!(
                evaluate(&format!("load('figure','circle',0,8); {call}")).is_err(),
                "{call}"
            );
        }
        // Classic reads a parameter value with lua_tonumber, so text that is
        // not a number selects zero rather than rejecting the filter.
        let output =
            evaluate("load('figure','circle',0,8); effect('单色化','color','0xff0000junk')")
                .unwrap();
        let color = output
            .buffer_ops
            .iter()
            .find_map(|op| match &op.transfer {
                ScriptBufferTransfer::FilterObject(ScriptFilter::Monochrome { color, .. }) => {
                    Some(*color)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected monochrome: {:?}", output.buffer_ops));
        assert_eq!(color, 0);
    }

    #[test]
    fn filtered_particle_draws_reuse_the_small_image_with_a_hard_limit() {
        let output = evaluate("load('figure','圆',0xffffff,15); effect('模糊','范围',5); effect(); assert(obj.w==40 and obj.h==40); for i=1,1500 do draw(i,0) end").unwrap();
        assert_eq!(output.draws.len(), 1500);
        assert_eq!(output.buffer_ops.len(), 2);
        assert_eq!(output.effects, [ScriptEffectCall::ContinueStack]);
        assert!(evaluate("load('figure','circle',0,256); obj.w=1; obj.h=1; effect('Blur'); for i=1,16385 do draw() end").is_err());
        assert!(
            evaluate("load('figure','circle',0,5); effect('Blur'); for i=1,16385 do draw() end")
                .is_err()
        );
    }

    #[test]
    fn draw_and_transfer_snapshots_share_native_payloads() {
        let result = evaluate("load('text',string.rep('a',262144)); for i=1,1024 do draw() end; copybuffer('tmp','obj')").unwrap();
        let Some(ScriptResource::Text { text, .. }) = &result.draws[0].resource else {
            panic!()
        };
        assert_eq!(Arc::strong_count(text), 1025);
        let mut pool = OutputPool {
            string_bytes: MAX_OUTPUT_STRING_BYTES,
            ..Default::default()
        };
        let mut vm = Vm::sandbox(LuaVersion::Lua51).build();
        assert!(pool.string(Value::Str(vm.intern_str("x"))).is_err());
    }

    #[test]
    fn omitted_load_type_falls_back_to_a_text_resource() {
        let output = evaluate("assert(load('40.0%')); draw()").unwrap();
        let Some(ScriptResource::Text {
            text, speed, time, ..
        }) = &output.draws[0].resource
        else {
            panic!("expected an implicitly typed text resource");
        };
        assert_eq!(text.as_ref(), "40.0%");
        assert_eq!((*speed, *time), (0.0, 0.0));
    }

    #[test]
    fn rand_is_deterministic_and_consistent_between_the_global_and_obj_forms() {
        // The value is only observable through a draw, so route it through a figure size.
        let probe = |body: &str, context: &ScriptDrawContext<'_>| match evaluate_script_draw(
            body,
            context,
            &ScriptDrawBudget::default(),
        ) {
            Ok(output) => match output.draws[0].resource {
                Some(ScriptResource::Figure { size, .. }) => size,
                _ => panic!("expected a figure"),
            },
            Err(error) => panic!("{error}"),
        };
        let body = "local a = obj.rand(0,100)\nlocal b = rand(0,100)\nassert(a == b)\nobj.load(\"figure\",\"円\",0xffffff,a)";
        let first = probe(body, &context());
        let second = probe(body, &context());
        assert_eq!(first, second);
        // A different object sees a different value with the same seed rules.
        let other = probe(
            body,
            &ScriptDrawContext {
                object_id: 8,
                ..context()
            },
        );
        assert_ne!(first, other);
    }

    #[test]
    fn rand_changes_with_object_and_frame_but_shares_on_negative_seed() {
        // The value is only observable through a draw, so route it through a figure size.
        let value_for = |object_id: i64, frame: i32, seed: Option<f64>| {
            let body = match seed {
                Some(seed) => format!(
                    "local v = obj.rand(0,100,{seed})\nobj.load(\"figure\",\"円\",0xffffff,v)"
                ),
                None => {
                    "local v = obj.rand(0,100)\nobj.load(\"figure\",\"円\",0xffffff,v)".to_owned()
                }
            };
            let context = ScriptDrawContext {
                object_id,
                frame,
                ..context()
            };
            match evaluate_script_draw(&body, &context, &ScriptDrawBudget::default()) {
                Ok(output) => match output.draws[0].resource {
                    Some(ScriptResource::Figure { size, .. }) => size,
                    _ => panic!("expected a figure"),
                },
                Err(error) => panic!("{error}"),
            }
        };
        assert_ne!(value_for(1, 0, None), value_for(2, 0, None));
        assert_ne!(value_for(1, 0, None), value_for(1, 1, None));
        // A negative seed shares the sequence across objects, as ExEdit documents.
        assert_eq!(value_for(1, 0, Some(-5.0)), value_for(2, 0, Some(-5.0)));
    }

    #[test]
    fn rand_matches_shared_seed_vectors_and_integer_indices() {
        // Derived from the classic 32-bit mixer, independent of clip identity.
        evaluate(
            r#"
            local expected = {25,35,72,49,59,15,87,72}
            local directions = {-1,1}
            for f=0,7 do
                assert(rand(100,0,-1,f) == expected[f+1])
                assert(obj.rand(0,100,-1,f) == expected[f+1])
                assert(directions[rand(1,2,-1,f)] ~= nil)
            end
            assert(rand(0,1,-1,0) == 1 and rand(0,1,-1,1) == 0)
            assert(rand(-3,-3) == -3)
            assert(rand(-3.9, -3.1) == -3)
            assert(rand(-2147483648,2147483647,-2147483648,-1) <= 2147483647)
        "#,
        )
        .unwrap();
    }

    #[test]
    fn rand_supports_integer_array_indices() {
        let output = evaluate_script_draw(
            "local values = {10,20,30,40}\nlocal i = obj.rand(1,4,9,0)\nassert(values[i] ~= nil)\nobj.load(\"figure\",\"円\",0xffffff,values[i])",
            &context(),
            &ScriptDrawBudget::default(),
        )
        .expect("array index rand script");
        assert!(matches!(
            output.draws[0].resource,
            Some(ScriptResource::Figure { size, .. }) if (10.0..=40.0).contains(&size) && (size as i32) % 10 == 0
        ));
    }

    #[test]
    fn dialog_values_arrive_as_globals_with_their_types() {
        let context = ScriptDrawContext {
            dialog: Some("spacex=8;color=0xffffff;name=\"四边形\";flag=true;bare=unset"),
            ..context()
        };
        evaluate_script_draw(
            r#"
            assert(spacex == 8)
            assert(color == 0xffffff)
            assert(name == "四边形")
            assert(flag == true)
            -- The block is Lua: a bare identifier assigns that global — nil here —
            -- exactly as ExEdit evaluates it.
            assert(bare == nil)
            assert(pos == nil)
            obj.load("figure", "円", 0xffffff, 10)
            obj.ox = spacex
            "#,
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn drawing_apis_work_without_the_obj_prefix() {
        // lua.txt documents "obj. can be omitted" for every drawing API, and the
        // corpus takes the offer (`drawpoly(x0,y0,…)` appears bare 46 times).
        let output = evaluate(
            r#"
            load("figure", "円", 0xffffff, 40)
            setoption("blend", "add")
            obj.ox = 15
            draw()
            copybuffer("obj", "tmp")
            draw()
            "#,
        )
        .unwrap();
        assert_eq!(output.draws.len(), 2);
        assert_eq!(output.draws[0].blend, ScriptBlend::Add);
        assert_eq!(output.draws[0].transform.ox, 15.0);
        assert_eq!(
            output.draws[1].resource,
            Some(ScriptResource::Buffer { name: "obj".into() })
        );
    }

    #[test]
    fn drawpoly_records_the_quad_and_the_texture_coordinates() {
        let output = evaluate(
            r#"
            obj.load("figure","円",0xffffff,50)
            obj.rz = 45.0
            obj.drawpoly(-50,-50,0, 50,-50,0, 50,50,0, -50,50,0, 0,0, 50,0, 50,50, 0,50, 0.5)
            "#,
        )
        .unwrap();
        assert_eq!(output.draws.len(), 1);
        let draw = &output.draws[0];
        assert_eq!(draw.transform.rz, 45.0);
        let quad = draw.quad.expect("quad recorded");
        assert_eq!(quad.points[0], [-50.0, -50.0, 0.0]);
        assert_eq!(quad.points[3], [-50.0, 50.0, 0.0]);
        assert_eq!(quad.uv, Some([0.0, 0.0, 50.0, 0.0, 50.0, 50.0, 0.0, 50.0]));
        // The explicit alpha replaced obj.alpha for this draw.
        assert_eq!(draw.transform.alpha, 0.5);
    }

    #[test]
    fn drawpoly_without_coordinates_maps_the_whole_resource() {
        let output = evaluate(
            r#"
            obj.load("text","MM")
            obj.drawpoly(-40,-10,0, 40,-10,0, 40,10,0, -40,10,0)
            "#,
        )
        .unwrap();
        let quad = output.draws[0].quad.expect("quad recorded");
        assert!(quad.uv.is_none());
        assert_eq!(draw_points_x(&quad), [-40.0, 40.0, 40.0, -40.0]);
    }

    #[test]
    fn drawpoly_keeps_a_depth_per_corner_alongside_texture_and_alpha() {
        // The full twenty-one argument form, in the order classic ExEdit
        // reads it: four (x, y, z) triples, eight texture coordinates, then a
        // twelfth-bit transparency.
        let output = evaluate(
            "obj.load('figure','円',0,10); \
             obj.drawpoly(-10,-20,5, 30,-20,5, 30,20,-5, -10,20,-5, \
                          0,0, 40,0, 40,40, 0,40, 0.25)",
        )
        .unwrap();
        let quad = output.draws[0].quad.expect("quad recorded");
        assert_eq!(
            quad.points,
            [
                [-10.0, -20.0, 5.0],
                [30.0, -20.0, 5.0],
                [30.0, 20.0, -5.0],
                [-10.0, 20.0, -5.0]
            ]
        );
        assert_eq!(quad.uv, Some([0.0, 0.0, 40.0, 0.0, 40.0, 40.0, 0.0, 40.0]));
        // A transparent value of 0.25 leaves three quarters opaque.
        assert_eq!(output.draws[0].transform.alpha, 0.75);
    }

    #[test]
    fn drawpoly_reads_a_table_argument_as_zero_like_classic() {
        // Every argument goes through `lua_tonumber`, which yields zero for a
        // table, so the call records a degenerate quad instead of failing.
        let output = evaluate("obj.drawpoly({0,0,0, 1,0,0, 1,1,0, 0,1,0})").unwrap();
        let quad = output.draws[0].quad.expect("quad recorded");
        assert_eq!(quad.points, [[0.0; 3]; 4]);
        assert!(quad.uv.is_none());
        // A partial list mixes the numbers it can read with zeros for the rest.
        let output =
            evaluate("obj.load('figure','円',0,10); obj.drawpoly(5,6,0, {1}, 40,20,0, 40,60,0)")
                .unwrap();
        let quad = output.draws[0].quad.expect("quad recorded");
        assert_eq!(
            quad.points,
            [
                [5.0, 6.0, 0.0],
                [0.0, 40.0, 20.0],
                [0.0, 40.0, 60.0],
                [0.0, 0.0, 0.0]
            ]
        );
    }

    #[test]
    fn drawpoly_trailing_argument_is_a_twelfth_bit_transparency() {
        // Classic computes `0x1000 - trunc(v * 0x1000)`, so zero is opaque and
        // one is fully transparent, unlike `obj.draw`'s alpha argument.
        let corners = "-40,-20,0, 40,-20,0, 40,20,0, -40,20,0";
        let uvs = "0,0, 80,0, 80,40, 0,40";
        for (value, expected) in [("0", 1.0), ("0.25", 0.75), ("0.5", 0.5), ("1", 0.0)] {
            let output = evaluate(&format!(
                "obj.load('figure','円',0,10); obj.drawpoly({corners}, {uvs}, {value})"
            ))
            .unwrap();
            assert_eq!(output.draws[0].transform.alpha, expected, "{value}");
        }
        // Classic also accepts a partial texture list: the corners a script does
        // not name read as zero instead of rejecting the call.
        let output = evaluate(&format!(
            "obj.load('figure','円',0,10); obj.drawpoly({corners}, 1, 2)"
        ))
        .unwrap();
        let quad = output.draws[0].quad.expect("quad recorded");
        assert_eq!(quad.uv, Some([1.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]));
        // No twenty-first argument leaves the draw's own alpha in place.
        assert_eq!(output.draws[0].transform.alpha, 1.0);
    }

    #[test]
    fn copybuffer_into_the_object_switches_the_resource_to_the_buffer() {
        let output = evaluate(
            r#"
            obj.setoption("drawtarget","tempbuffer")
            obj.load("figure","円",0xffffff,20)
            obj.draw()
            obj.copybuffer("obj","tmp")
            obj.setoption("drawtarget","framebuffer")
            obj.draw()
            "#,
        )
        .unwrap();
        // The first draw went to the virtual buffer; after the copy the object image
        // is that buffer, so the second draw stamps it onto the frame.
        assert_eq!(output.draws[0].target, ScriptDrawTarget::Temp);
        assert_eq!(
            output.draws[1].resource,
            Some(ScriptResource::Buffer { name: "obj".into() })
        );
        assert_eq!(output.draws[1].target, ScriptDrawTarget::Frame);
    }

    #[test]
    fn copybuffer_from_the_object_records_a_transfer_with_the_snapshot() {
        let output = evaluate(
            r#"
            obj.load("figure","四角形",0xffffff,10)
            obj.draw()
            obj.copybuffer("cache:org","obj")
            "#,
        )
        .unwrap();
        assert_eq!(output.buffer_ops.len(), 1);
        let op = &output.buffer_ops[0];
        assert_eq!(op.after_draw, 1);
        assert_eq!(
            op.transfer,
            ScriptBufferTransfer::BufferFromResource {
                destination: "cache:org".into(),
                resource: Some(ScriptResource::Figure {
                    name: "四角形".into(),
                    color: Some(0xffffff),
                    size: 10.0,
                    line: 0.0,
                    round: false,
                    aspect: 0.0,
                }),
            }
        );
    }

    #[test]
    fn temp_target_clamps_explicit_sizes_and_zero_preserves_the_current_canvas() {
        let output = evaluate(
            r#"
            setoption('drawtarget','tempbuffer',1e9,3)
            setoption('drawtarget','tempbuffer',0,0)
            load('tempbuffer'); assert(obj.w==8192 and obj.h==3)
            assert(not load('tempbuffer',-1,0,1,1))
            assert(not load('tempbuffer',1e30,0,1,1))
        "#,
        )
        .unwrap();
        assert_eq!(output.buffer_ops.len(), 2);
        assert!(matches!(
            output.buffer_ops[0].transfer,
            ScriptBufferTransfer::ClearTemp {
                width: 8192,
                height: 3
            }
        ));
    }

    #[test]
    fn loading_the_tempbuffer_selects_it_as_the_resource() {
        let output = evaluate(
            r#"
            obj.load("tempbuffer")
            obj.draw()
            "#,
        )
        .unwrap();
        assert_eq!(
            output.draws[0].resource,
            Some(ScriptResource::Buffer { name: "obj".into() })
        );
        assert_eq!(
            output.buffer_ops[0].transfer,
            ScriptBufferTransfer::BufferFromResource {
                destination: "obj".into(),
                resource: Some(ScriptResource::Buffer { name: "tmp".into() })
            }
        );
    }

    #[test]
    fn getvalue_reads_the_base_transform_in_its_own_units() {
        let base = super::ScriptBaseValues {
            x: 120.0,
            y: -40.0,
            rz: 45.0,
            zoom: 250.0,
            alpha: 0.5,
            ..super::ScriptBaseValues::default()
        };
        let context = ScriptDrawContext {
            base: Some(&base),
            ..context()
        };
        evaluate_script_draw(
            r#"
            assert(obj.x==120 and obj.y==-40 and obj.z==0)
            assert(obj.getvalue("x") == 120)
            assert(getvalue('X')==120 and getvalue('layer1.X')==120)
            assert(select('#', getvalue('layer0.x'))==0 and getvalue('layer101.x')==nil)
            assert(getvalue('layer7.x')==nil and getvalue('layer1.x',-1)==nil)
            assert(obj.getvalue("y") == -40)
            assert(obj.getvalue("rz") == 45)
            -- getvalue's zoom is 100-based, unlike obj.zoom's 1.0.
            assert(obj.getvalue("zoom") == 250)
            assert(obj.getvalue("alpha") == 0.5)
            "#,
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn getvalue_reads_trackbars_by_index_and_name() {
        let context = ScriptDrawContext {
            tracks: &[("track0".to_owned(), 3.5), ("speed".to_owned(), 12.0)],
            ..context()
        };
        evaluate_script_draw(
            r#"
            assert(obj.getvalue(0) == 3.5)
            assert(obj.getvalue("track.speed") == 12)
            obj.track0=999; obj.time=99; obj.totalframe=2
            assert(getvalue('0',0.1)==3.5 and getvalue(0)==3.5 and getvalue('track.speed',0.5)==12)
            assert(getvalue('time')==0 and getvalue('time',0,-1)==29/30)
            assert(getvalue('time',0,1)==29/30 and getvalue('time',0.5,0)==0.5)
            assert(getvalue(3,0,-1)==nil)
            assert(getoption("track_mode")==0 and getoption("track_mode",3)==0)
            assert(select('#',getoption('track_mode',4))==0 and getoption('track_mode',-1)==nil)
            -- A value the object does not carry reads as nil.
            assert(obj.getvalue(3) == nil)
            "#,
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn time_and_duration_follow_sub_one_fps_scenes() {
        let slow = ScriptDrawContext {
            frame: 1,
            totalframe: 3,
            fps: 0.5,
            ..context()
        };
        evaluate_script_draw(
            "assert(obj.time == 2 and obj.totaltime == 6 and obj.framerate == 0.5)",
            &slow,
            &Default::default(),
        )
        .unwrap();
    }

    #[test]
    fn getvalue_with_a_time_samples_the_keyframed_curve() {
        let points = |values: [(i64, f64, &str); 3]| {
            values
                .into_iter()
                .map(|(frame, value, interp)| {
                    serde_json::json!({"frame": frame, "value": value, "interp": interp})
                })
                .collect::<Arc<[_]>>()
        };
        let base = super::ScriptBaseValues {
            x: 40.0,
            curve: BTreeMap::from([(
                "x".to_owned(),
                super::ScriptCurve {
                    fps: 30.0,
                    expression: None,
                    time_offset: 0.0,
                    points: points([
                        (0, 0.0, "linear"),
                        (30, 100.0, "linear"),
                        (60, 200.0, "linear"),
                    ]),
                },
            )])
            .into(),
            ..super::ScriptBaseValues::default()
        };
        let linear_context = ScriptDrawContext {
            base: Some(&base),
            ..context()
        };
        evaluate_script_draw(
            r#"
            assert(obj.getvalue("x", 0.0) == 0)
            assert(obj.getvalue("x", 0.5) == 50)
            assert(obj.getvalue("x", 1.5) == 150)
            assert(obj.getvalue("x", 3.0) == 200)
            assert(obj.getvalue("x", 1e9) == 200)
            assert(obj.getvalue("x", 1e308) == 200)
            assert(obj.getvalue("x", -1e308) == 0)
            assert(obj.getvalue("x", -1.0) == 0)
            -- An unanimated field reads its constant at any time.
            assert(obj.getvalue("y", 1.0) == 0)
            obj.load("figure", "円", 0xffffff, 10)
            "#,
            &linear_context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
        // A held segment keeps its value: the picture shows 0 until frame 30, so the
        // query must not invent the linear midpoint.
        let held = super::ScriptBaseValues {
            curve: BTreeMap::from([(
                "x".to_owned(),
                super::ScriptCurve {
                    fps: 30.0,
                    expression: None,
                    time_offset: 0.0,
                    points: points([
                        (0, 0.0, "none"),
                        (30, 100.0, "linear"),
                        (60, 200.0, "linear"),
                    ]),
                },
            )])
            .into(),
            ..super::ScriptBaseValues::default()
        };
        let held_context = ScriptDrawContext {
            base: Some(&held),
            ..context()
        };
        evaluate_script_draw(
            r#"
            assert(obj.getvalue("x", 0.5) == 0)
            assert(obj.getvalue("x", 1.0) == 100)
            "#,
            &held_context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn invalid_sections_and_unknown_getvalue_targets_fail_by_name() {
        for body in [
            "obj.getvalue(\"x\", 0.5, 'invalid')",
            "obj.getvalue(\"ぼかし\", \"範囲\")",
            "getvalue('x','item')",
            "obj.getvalue(\"pos\")",
        ] {
            let error = evaluate(body).unwrap_err();
            assert!(
                matches!(error, ScriptDrawError::Unsupported(_)),
                "{body} -> {error:?}"
            );
        }
    }

    #[test]
    fn a_saved_dofile_alias_follows_the_entry_that_calls_it() {
        // One animation batch shares a VM, so a script can save `dofile` as a
        // global. The entry that calls the alias must supply the roots, not the
        // entry that bound it.
        let root = std::env::temp_dir().join("freya-draw-test-dofile-alias");
        let (first, second) = (root.join("first"), root.join("second"));
        for (dir, answer) in [(&first, "first"), (&second, "second")] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("helper.lua"), format!("return '{answer}'\n")).unwrap();
        }
        let first = ScriptDrawContext {
            module_dir: Some(&first),
            ..context()
        };
        let second = ScriptDrawContext {
            module_dir: Some(&second),
            ..context()
        };
        let mut batch = ScriptAnimationBatch::default();
        let budget = ScriptDrawBudget::default();
        batch
            .evaluate("include = dofile", &first, &budget, None)
            .unwrap();
        batch
            .evaluate(
                "assert(include('helper.lua') == 'second' and dofile('helper.lua') == 'second')",
                &second,
                &budget,
                None,
            )
            .unwrap();
        batch
            .evaluate(
                "assert(include('helper.lua') == 'first' and dofile('helper.lua') == 'first')",
                &first,
                &budget,
                None,
            )
            .unwrap();
    }

    #[test]
    fn image_loads_resolve_against_the_script_directory() {
        // `dofile` runs a helper from the script's own directory, like ExEdit's
        // base library, and returns the helper's results to the caller.
        let dir = std::env::temp_dir().join("freya-draw-test-dofile");
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(
            dir.join("lib/helper.lua"),
            "shared = (shared or 0) + 1\nreturn shared, 'ok'\n",
        )
        .unwrap();
        let scripted = ScriptDrawContext {
            module_dir: Some(&dir),
            ..context()
        };
        let output = evaluate_script_draw(
            r#"local a,b = dofile(getinfo("script_path").."lib/helper.lua")
               assert(a==1 and b=='ok')
               assert(dofile('lib\\helper.lua')==2)
               assert(shared==2)
               obj.ox=shared; obj.draw()"#,
            &scripted,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
        assert_eq!(output.draws[0].transform.ox, 2.0);
        // A path outside both roots is refused instead of executed, and a
        // missing helper raises the same kind of error Lua's dofile does.
        let outside = std::env::temp_dir().join("freya-draw-test-dofile-outside.lua");
        std::fs::write(&outside, "escaped = true\n").unwrap();
        for body in [
            format!("dofile({:?})", outside.to_string_lossy()),
            "dofile('lib/missing.lua')".to_owned(),
            "dofile()".to_owned(),
        ] {
            assert!(
                matches!(
                    evaluate_script_draw(&body, &scripted, &ScriptDrawBudget::default()),
                    Err(ScriptDrawError::Runtime(_))
                ),
                "{body}"
            );
        }

        let dir = std::env::temp_dir().join("freya-draw-test-image");
        std::fs::create_dir_all(dir.join("texture")).unwrap();
        std::fs::write(
            dir.join("texture/dot.png"),
            b"not really a png, path resolution only",
        )
        .unwrap();
        let context = ScriptDrawContext {
            module_dir: Some(&dir),
            ..context()
        };
        let output = evaluate_script_draw(
            r#"assert(obj.load("image", "texture\\dot.png") == true)
               assert(obj.load("image",getinfo("script_path").."texture\\dot.png"))
               local w,h=obj.getinfo("image_max"); assert(w==8192 and h==8192)
               assert(getinfo("saving")==false); obj.draw()"#,
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
        // The two loads differ only in separator style; compare components, so
        // the assertion holds on a platform that accepts either.
        let Some(ScriptResource::Image { path }) = &output.draws[0].resource else {
            panic!("image load should record a resource");
        };
        assert_eq!(
            std::path::Path::new(path.as_ref()),
            dir.join("texture/dot.png")
        );
    }

    #[test]
    fn missing_image_reports_failure_and_clears_previous_resource() {
        let output = evaluate(
            r#"
            load('figure','circle',0,10)
            assert(not load('image','missing.png'))
            assert(obj.w==0 and obj.h==0)
        "#,
        )
        .unwrap();
        assert!(output.draws.is_empty());
    }

    #[test]
    fn pathless_image_loads_and_filters_on_an_empty_image_keep_running() {
        // `obj.load()` and `obj.setfont(nil, …)` return before touching the
        // object in classic, so the loaded image and the font stay as they were.
        let kept = evaluate(
            r#"
            load('figure','circle',0xffffff,10)
            assert(load() == nil)
            assert(obj.w==20 and obj.h==20)
            setfont('黑体',40)
            setfont(nil,12)
            setfont()
            draw()
            "#,
        )
        .unwrap();
        assert_eq!(kept.draws[0].font.name.as_ref(), "黑体");
        assert_eq!(kept.draws[0].font.size, 40.0);
        // Classic reads the path with lua_tostring, clears the image when it is
        // absent, and filters that empty image without raising.
        let output = evaluate(
            r#"
            load('figure','circle',0,10)
            assert(not load('image'))
            assert(obj.w==0 and obj.h==0)
            effect('渐变','强度',50,'color',0xff0000)
            effect('色调修正','亮度',150)
            assert(obj.w==0 and obj.h==0)
        "#,
        )
        .unwrap();
        assert!(output.draws.is_empty());
        assert!(output.buffer_ops.is_empty());
        // A script that never loaded anything keeps reporting the filter as
        // unsupported instead of silently treating the image as empty.
        // A script that never loaded anything keeps its previous answer: an
        // animation queues the filter for the layer stack, while a custom
        // object still reports it as unsupported.
        assert!(matches!(
            evaluate_script_animation("effect('渐变')", &context(), &Default::default()),
            Ok(ref output)
                if matches!(
                    output.effects.as_slice(),
                    [ScriptEffectCall::LayerFilter(ScriptFilter::Gradient(_))]
                )
        ));
        assert!(matches!(
            evaluate("effect('渐变')"),
            Err(ScriptDrawError::Unsupported(_))
        ));
    }

    #[test]
    fn setanchor_succeeds_as_an_editor_affordance() {
        evaluate("obj.setanchor(\"track\", 2)").unwrap();
    }

    #[test]
    fn frame_captures_use_host_dimensions_and_ordered_integer_regions() {
        let out = evaluate(
            r#"
            obj.screen_w=1; obj.screen_h=2
            assert(load('framebuffer') and obj.w==1920 and obj.h==1080); draw()
            assert(load('framebuffer',1.5,2.5,3.5,5.5) and obj.w==4 and obj.h==6)
            assert(not load('framebuffer',1919,0,2,2) and obj.w==0 and obj.h==0)
            assert(not load('framebuffer',-1,0,1,1))
            assert(not load('framebuffer',0,0,1/0,1))
            assert(copybuffer('tmp','frm') and obj.w==0)
            assert(load('tempbuffer',1919,1079,1,1) and obj.w==1)
            assert(copybuffer('obj','framebuffer') and obj.w==1920 and obj.h==1080)
        "#,
        )
        .unwrap();
        assert_eq!(out.buffer_ops.len(), 5);
        assert_eq!(out.buffer_ops[0].after_draw, 0);
        assert_eq!(out.buffer_ops[1].after_draw, 1);
        assert_eq!(
            out.buffer_ops[1].transfer,
            ScriptBufferTransfer::CaptureFrame {
                destination: "obj".into(),
                x: 2,
                y: 2,
                width: 4,
                height: 6,
            }
        );
        assert_eq!(
            out.buffer_ops[2].transfer,
            ScriptBufferTransfer::CaptureFrame {
                destination: "tmp".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }
        );
        assert_eq!(out.buffer_ops[0].transfer, out.buffer_ops[4].transfer);
    }

    #[test]
    fn unavailable_buffer_sources_fail_instead_of_inventing_content() {
        for body in [
            "obj.copybuffer(\"cache:a\",\"frm\")",
            "obj.copybuffer(\"framebuffer\",\"obj\")",
            "obj.copybuffer(\"obj\",\"image:x.png\")",
        ] {
            let error = evaluate(body).unwrap_err();
            assert!(
                matches!(error, ScriptDrawError::Unsupported(_)),
                "{body} -> {error:?}"
            );
        }
    }

    #[test]
    fn getoption_reports_the_camera_script_name_and_sections() {
        let context = ScriptDrawContext {
            camera: Some(ScriptCamera {
                x: 12.0,
                y: -8.0,
                z: 900.0,
                tx: 1.0,
                ty: 2.0,
                tz: 3.0,
                roll: 15.0,
                fov: 30.0,
            }),
            ..context()
        };
        evaluate_script_draw(
            r#"
            local cam = obj.getoption("camera_param")
            assert(cam.rz==15 and math.abs(cam.ux^2+cam.uy^2+cam.uz^2-1)<1e-8)
            assert(cam.x == 12 and cam.y == -8 and cam.z == 900)
            assert(cam.tx == 1 and cam.tz == 3 and cam.fov == 30)
            cam.x = 90
            obj.screen_h = 0
            local again = getoption("camera_param")
            assert(again.x == 12 and math.abs(again.d - 540/math.tan(math.rad(15))) < 1e-8)
            assert(obj.getoption("script_name") == "test@sample")
            obj.script_name = "changed"
            assert(getoption("script_name",0,true) == "test@sample")
            assert(getoption("script_name",-1)=="" and getoption("script_name",1e100,true)=="")
            assert(getoption("camera_mode") ~= 0)
            assert(getoption("gui")==false and getoption("multi_object")==false)
            assert(obj.getoption("section_num") == 1)
            obj.load("figure", "円", 0xffffff, 10)
            "#,
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn getoption_without_a_camera_reports_classic_defaults_but_mode_zero() {
        evaluate_script_draw(
            r#"
            local cam = obj.getoption("camera_param")
            assert(cam.x==0 and cam.y==0 and cam.z==-1024 and cam.d==4194304)
            assert(cam.tx==0 and cam.ty==0 and cam.tz==0 and cam.rz==0)
            assert(cam.ux==0 and cam.uy==-1 and cam.uz==0)
            cam.tx=5
            assert(getoption("camera_param").tx==0)
            assert(getoption("camera_mode") == 0)
            obj.load("figure", "円", 0xffffff, 10)
            "#,
            &context(),
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn unsupported_getoption_queries_fail_by_name() {
        for body in [
            "obj.getoption(\"unknown\")",
            "obj.getoption(\"script_name\", 1.5)",
            "obj.getoption(\"track_mode\", \"vx\")",
        ] {
            let error = evaluate(body).unwrap_err();
            assert!(
                matches!(error, ScriptDrawError::Unsupported(_)),
                "{body} -> {error:?}"
            );
        }
    }

    #[test]
    fn dialog_table_literals_arrive_as_lua_tables() {
        let context = ScriptDrawContext {
            dialog: Some("pos={-100,-100,0, 100,-100,0, 100,100,0, -100,100,0}; size=25"),
            ..context()
        };
        evaluate_script_draw(
            r#"
            assert(pos[1] == -100)
            assert(pos[10] == -100)
            assert(#pos == 12)
            assert(size == 25)
            obj.load("figure", "円", 0xffffff, size)
            "#,
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn dialog_locals_reach_the_script_body() {
        // ExEdit writes checkbox defaults as `local` declarations in the dialog
        // block (e.g. --dialog:辅助/chk,local P_VIEW=1); the body reads them, so
        // the block has to run as part of the body, not beside it.
        let context = ScriptDrawContext {
            dialog: Some("local P_VIEW=1; local scale={2,4,8}"),
            ..context()
        };
        evaluate_script_draw(
            r#"
            assert(P_VIEW == 1)
            assert(scale[2] == 4)
            obj.load("figure", "円", 0xffffff, scale[P_VIEW])
            "#,
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn pixel_apis_ask_for_pixels_then_serve_them_on_the_retry() {
        // First pass without pixels: the marker error the rasterizer turns into a
        // retry with the object image rasterized.
        let error = evaluate("obj.getpixel()").unwrap_err();
        assert!(matches!(error, ScriptDrawError::NeedsPixels { .. }));

        // Retry with a 2x2 image: a red pixel at (1,0), transparent elsewhere.
        let pixels = super::ScriptPixels {
            width: 2,
            height: 2,
            rgba: vec![0, 0, 0, 0, 255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0],
        };
        let context = ScriptDrawContext {
            pixels: Some(pixels),
            ..context()
        };
        evaluate_script_draw(
            r#"
            local w, h = obj.getpixel()
            assert(w == 2 and h == 2)
            local col, a = obj.getpixel(1, 0)
            assert(col == 0xff0000 and a == 1.0)
            local r, g, b, al = obj.getpixel(1, 0, "rgb")
            assert(r == 255 and g == 0 and b == 0 and al == 255)
            -- Out of range reads transparent.
            local c2, a2 = obj.getpixel(9, 9)
            assert(c2 == 0 and a2 == 0)
            local data, dw, dh = obj.getpixeldata()
            assert(dw == 2 and dh == 2)
            assert(data[5] == 255 and data[8] == 255)
            obj.load("figure", "円", 0xffffff, 10)
            "#,
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn pixel_blend_applies_to_writes_and_copies_but_not_draws_or_bulk_data() {
        let ctx = ScriptDrawContext {
            pixels: Some(ScriptPixels {
                width: 2,
                height: 1,
                rgba: vec![0; 8],
            }),
            ..context()
        };
        let output=evaluate_script_draw(r#"
            pixeloption('type','yc'); putpixel(0,0,1024,128,-128,4096); putpixel(1,0,1024,80,-80,2048)
            pixeloption('blend',1); copypixel(0,0,1,0)
            local y,b,r,a=getpixel(0,0); assert(y==1536 and b==168 and r==-168 and a==4096)
            pixeloption('blend',8); putpixel(0,0,2000,0,0,4096)
            y,b,r,a=getpixel(0,0); assert(y==2000 and b==168 and r==-168)
            pixeloption('blend',9); putpixel(0,0,0,-100,200,4096)
            y,b,r,a=getpixel(0,0); assert(y==2000 and b==-100 and r==200)
            pixeloption('blend'); putpixel(0,0,1234,0,0,0); assert(getpixel(0,0)==1234)
            pixeloption('blend',1); putpixeldata((getpixeldata('work'))); assert(getpixel(0,0)==0); draw()
        "#,&ctx,&Default::default()).unwrap();
        assert_eq!(output.draws[0].blend, ScriptBlend::Normal);
    }

    #[test]
    fn signed_yc_survives_copy_and_draw_until_a_bulk_rgba_replacement() {
        let ctx = ScriptDrawContext {
            pixels: Some(ScriptPixels {
                width: 2,
                height: 1,
                rgba: vec![255, 0, 0, 255, 0, 0, 255, 128],
            }),
            ..context()
        };
        evaluate_script_draw(r#"
            local y,cb,cr,a=getpixel(0,0,'yc'); assert(y==1225 and cb==-691 and cr==2048 and a==4096)
            pixeloption('type','yc'); y,cb,cr,a=getpixel(1,0); assert(y==467 and cb==2048 and cr==-333 and a==2056)
            putpixel(0,0,2048,0,0,2048); draw(); copypixel(1,0,0,0)
            local r,g,b,a=getpixel(1,0,'rgb'); assert(r==128 and g==128 and b==128 and a==128)
            local _,opacity=getpixel(1,0,'col'); assert(opacity==0.5)
            y,cb,cr,a=getpixel(1,0); assert(y==2048 and cb==0 and cr==0 and a==2048)
            putpixel(0,0,5000,-2200,100,4096); y,cb,cr,a=getpixel(0,0); assert(y==5000 and cb==-2200)
            putpixeldata((getpixeldata())); assert(getpixel(1,0)==2056)
            assert(getpixel(1,1)==0)
        "#,&ctx,&Default::default()).unwrap();
    }

    #[test]
    fn pixel_writes_are_in_place_until_a_view_draw_or_copy_needs_a_snapshot() {
        let context = ScriptDrawContext {
            pixels: Some(ScriptPixels {
                width: 512,
                height: 512,
                rgba: vec![0; 512 * 512 * 4],
            }),
            ..context()
        };
        let output = evaluate_script_draw(
            r#"
            local w,h=obj.putpixel(); assert(w==512 and h==512)
            for x=0,511 do putpixel(x,0,0xff0000,1) end
            local view=getpixeldata(); draw(); copybuffer('cache:red','obj')
            putpixel(0,0,0x123456,0.5); obj.copypixel(1,0,0,0)
            copypixel(0,0,-1,0); copypixel(0,512,1,0); putpixel(-1,0,0,1)
            assert(view[1]==255 and view[2]==0 and view[4]==255)
            local c,a=getpixel(1,0); assert(c==0x123456 and a==2040/4096)
            pixeloption('type','rgb'); putpixel(0,0,1,2,3,4); draw()
            local r,g,b,a=getpixel(0,0); assert(r==1 and g==2 and b==3 and a==4)
            putpixel(0,0,0,0,255,255); draw()
        "#,
            &context,
            &Default::default(),
        )
        .unwrap();
        for (draw, expected) in
            output
                .draws
                .iter()
                .zip([[255, 0, 0, 255], [1, 2, 3, 4], [0, 0, 255, 255]])
        {
            let Some(ScriptResource::Pixels(image)) = &draw.resource else {
                panic!()
            };
            assert_eq!(image.rgba[..4], expected);
            assert_eq!(image.rgba[2044..2048], [255, 0, 0, 255]);
        }
        assert_eq!(output.draws.len(), 3);
        let super::ScriptBufferTransfer::BufferFromResource { resource, .. } =
            &output.buffer_ops[0].transfer
        else {
            panic!()
        };
        assert_eq!(resource, &output.draws[0].resource);
    }

    #[test]
    fn pixel_size_queries_follow_resources_without_consuming_the_raster_retry() {
        let body = r#"
            load('figure','square',0,4); obj.w=999
            local w,h=getpixel(); assert(w==8 and h==8)
            effect('裁剪遮罩','左',2,'上',1); w,h=putpixel(); assert(w==6 and h==7)
            load('figure','square',255,1); w,h=getpixel(); assert(w==2 and h==2)
        "#;
        evaluate(body).unwrap();
        let body = format!("{body} assert(getpixel(0,0)==255)");
        assert!(matches!(
            evaluate(&body),
            Err(ScriptDrawError::NeedsPixels { .. })
        ));
        let ctx = ScriptDrawContext {
            pixels: Some(ScriptPixels {
                width: 2,
                height: 2,
                rgba: [0, 0, 255, 255].repeat(4),
            }),
            ..context()
        };
        evaluate_script_draw(&body, &ctx, &Default::default()).unwrap();
        assert!(matches!(
            evaluate(
                "load('figure','square',0,4); copybuffer('cache:a','obj'); copybuffer('obj','cache:a'); getpixel()"
            ),
            Err(ScriptDrawError::NeedsPixels { .. })
        ));
    }

    #[test]
    fn pixel_views_are_isolated_and_never_reused_after_reload() {
        let ctx = ScriptDrawContext {
            pixels: Some(ScriptPixels {
                width: 1,
                height: 1,
                rgba: vec![0, 0, 255, 255],
            }),
            ..context()
        };
        let err = evaluate_script_draw(
            r#"
            load('figure','circle',255,1)
            local a=getpixeldata('alloc'); local b=getpixeldata(); local c=getpixeldata('work')
            assert(a[3]==255 and c[3]==0)
            a[1]=500; assert(b[1]==0); putpixeldata(a); a[1]=0
            pixeloption('type','rgb'); local r,g,b,alpha=getpixel(0,0)
            assert(r==255 and b==255 and alpha==255)
            load('figure','circle',0,1); local w,h=getpixel(); assert(w==2 and h==2)
            getpixel(0,0)
        "#,
            &ctx,
            &ScriptDrawBudget::default(),
        )
        .unwrap_err();
        assert!(
            matches!(err,ScriptDrawError::Unsupported(ref msg) if msg.contains("multiple")),
            "{err:?}"
        );
    }

    #[test]
    fn full_hd_pixel_roundtrip() {
        let context = ScriptDrawContext {
            pixels: Some(ScriptPixels {
                width: 1920,
                height: 1080,
                rgba: vec![0; 1920 * 1080 * 4],
            }),
            ..context()
        };
        evaluate_script_draw(
            r#"
          local d,w,h=getpixeldata()
          assert(w==1920 and h==1080 and d[w*h*4]==0)
          d[w*h*4]=255
          putpixeldata(d)
          local _,a=getpixel(w-1,h-1)
          assert(a==1)
        "#,
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn putpixeldata_writes_record_for_the_rasterizer() {
        let pixels = super::ScriptPixels {
            width: 1,
            height: 1,
            rgba: vec![0, 0, 0, 255],
        };
        let context = ScriptDrawContext {
            pixels: Some(pixels),
            ..context()
        };
        let output = evaluate_script_draw(
            "local data = obj.getpixeldata()\nfor i = 1, 3 do data[i] = 255 end\nobj.putpixeldata(data)",
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
        let Some(ScriptResource::Pixels(image)) = &output.draws[0].resource else {
            panic!("no pixels")
        };
        assert_eq!(image.rgba, [255; 4]);
    }

    #[test]
    fn frame_pixels_keep_signed_channels_and_separate_source_and_destination() {
        let context = ScriptDrawContext {
            pixels: Some(ScriptPixels {
                width: 2,
                height: 1,
                rgba: vec![1, 2, 3, 0, 4, 5, 6, 255],
            }),
            screen: (10, 4),
            ..context()
        };
        let output = evaluate_script_draw(
            r#"
            obj.screen_w=2; obj.screen_h=2
            pixeloption('put','frm')
            local w,h=putpixel(); assert(w==10 and h==4 and getpixel()==2)
            copypixel(7.5,2.5,0,0); copypixel(9,3,2,0); copypixel(-1,0,0,0)
            pixeloption('get','frm')
            assert(getpixel()==10)
            local c,a=getpixel(8,2); assert(c==0x010203 and a==1)
            local r,g,b,a=getpixel(8,2,'rgb'); assert(r==1 and g==2 and b==3 and a==255)
            local c,a,b,d=getpixel(10,0); assert(c==0 and a==0 and b==0 and d==0)
            local data,w,h=getpixeldata(); assert(w==2 and h==1 and data[4]==0)
            pixeloption('type','yc'); putpixel(9,3,6000,123,-78,0)
            pixeloption('blend',1); putpixel(9,3,200,10,-20,2048)
            pixeloption('blend'); copypixel(0,0,9,3)
            pixeloption('put','obj'); assert(putpixel()==2); copypixel(1,0,0,0)
            pixeloption('get','obj'); local y,b,r,a=getpixel(1,0)
            assert(y==6100 and b==128 and r==-88 and a==4096)
            assert(getpixel(0,0,'col')==0x010203)
        "#,
            &context,
            &Default::default(),
        )
        .unwrap();
        let ScriptBufferTransfer::WriteFrame(batch) = &output.buffer_ops[0].transfer else {
            panic!()
        };
        assert_eq!(batch.len(), 4);
        assert_eq!(batch[0], (28, [1, 2, 3, 255]));
        assert_eq!(batch[3].0, 0);
    }

    #[test]
    fn frame_pixel_batches_do_not_consume_an_operation_per_write() {
        let output = evaluate(
            r#"
            pixeloption('put','frm')
            for x=0,1600 do putpixel(x,1,0xabcdef,0) end
            copybuffer('tmp','frm'); putpixel(1,1,0,1); draw(); putpixel(3,3,0,1)
        "#,
        )
        .unwrap();
        assert_eq!(output.buffer_ops.len(), 4);
        assert!(
            matches!(&output.buffer_ops[0].transfer, ScriptBufferTransfer::WriteFrame(w) if w.len() == 1601)
        );
        assert!(matches!(
            output.buffer_ops[1].transfer,
            ScriptBufferTransfer::CaptureFrame { .. }
        ));
        assert_eq!(output.buffer_ops[2].after_draw, 0);
        assert_eq!(output.buffer_ops[3].after_draw, 1);
    }

    #[test]
    fn unsupported_pixel_destinations_never_overwrite_the_object() {
        for script in [
            "putpixeldata('tempbuffer',{},1,1)",
            "putpixeldata({},'tempbuffer')",
            "pixeloption('put','tmp')",
            "pixeloption('get','cache:x')",
            "pixeloption('blend',10)",
            "pixeloption('blend',1.5)",
        ] {
            assert!(matches!(
                evaluate(script),
                Err(ScriptDrawError::Unsupported(_))
            ));
        }
    }

    #[test]
    fn a_dialog_block_that_is_not_valid_lua_still_sets_its_parseable_values() {
        let context = ScriptDrawContext {
            dialog: Some("count=4; broken=?"),
            ..context()
        };
        // `?` fails to compile, so the block falls back to the typed parse and the
        // plain number still arrives.
        evaluate_script_draw(
            r#"
            assert(count == 4)
            obj.load("figure", "円", 0xffffff, count)
            "#,
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn getaudio_requests_a_mix_and_returns_samples_in_lua_order() {
        let body = r#"
            assert(getaudio == obj.getaudio)
            local t = {[4]=77}
            local n,rate,other = getaudio(t,'audiobuffer','pcm',3)
            assert(n==3 and rate==44100 and other==nil)
            assert(t[0]==nil and t[1]==-1 and t[2]==32767 and t[3]==-32768 and t[4]==77)
            local count,hz,buf = obj.getaudio(nil,'audiobuffer','pcm')
            assert(count==4 and hz==rate and #buf==4 and buf[4]==8192)
            buf[1] = 42
            assert(select(3, getaudio(nil,'audiobuffer','pcm',1))[1]==-1)
            assert(select('#',getaudio(nil,'audiobuffer','pcm',0))==0)
        "#;
        assert_eq!(evaluate(body), Err(ScriptDrawError::NeedsAudio));
        assert!(matches!(
            evaluate("error('needs-audio')"),
            Err(ScriptDrawError::Runtime(_))
        ));
        let samples = [-3.0 / 32768.0, 0.0, 2.0, 2.0, -2.0, -2.0, 0.5, 0.0];
        let audio = Arc::new(ScriptAudio::from_stereo(44_100, &samples).unwrap());
        let budget = ScriptDrawBudget::default();
        assert!(budget.supply_audio(audio.clone()));
        assert!(!budget.supply_audio(audio));
        evaluate_script_draw(body, &context(), &budget).unwrap();
    }

    #[test]
    fn dense_effect_and_draw_lists_keep_bounded_headroom() {
        let budget = ScriptDrawBudget::new(4_000_000);
        let output = evaluate_script_draw(
            r#"
                obj.load("figure","square",0xffffff,1)
                for i=1,150 do obj.effect(); obj.draw() end
            "#,
            &context(),
            &budget,
        )
        .unwrap();
        assert_eq!(output.effects.len(), 150);
        assert_eq!(output.draws.len(), 150);
        // A dense emitter stamps one loaded figure thousands of times per
        // frame; classic has no per-frame draw cap, so the ceiling sits above
        // a real procedural scene rather than at the old 4,096.
        let dense = evaluate_script_draw(
            "obj.load('figure','square',0xffffff,1); for i=1,8000 do obj.draw() end",
            &context(),
            &ScriptDrawBudget::new(50_000_000),
        )
        .unwrap();
        assert_eq!(dense.draws.len(), 8000);
        let budget = ScriptDrawBudget::new(4_000_000);
        assert!(matches!(
            evaluate_script_draw("for i=1,1025 do obj.effect() end", &context(), &budget),
            Err(ScriptDrawError::Runtime(error)) if error == "script effect limit exceeded"
        ));
    }

    #[test]
    fn movie_loads_by_object_time_caches_frames_and_rejects_bad_arguments() {
        use std::sync::Mutex;
        static CALLS: Mutex<Vec<(u64, bool)>> = Mutex::new(Vec::new());
        CALLS.lock().unwrap().clear();
        let mut ctx = context();
        ctx.frame = 6;
        ctx.fps = 30.0;
        ctx.module_dir = Some(Path::new(env!("CARGO_MANIFEST_DIR")));
        let body = r#"
            assert(obj.w==0 and obj.h==0, "initial dimensions")
            local duration=obj.load("movie","Cargo.toml")
            assert(duration==1.25 and obj.w==2 and obj.h==1, "duration and dimensions")
            assert(getpixel(0,0)==0x0a141e, "first frame color")
            local data=getpixeldata(); assert(data[4]==255 and data[8]==255, "opaque default")
            data[1]=99; assert(getpixel(0,0)==0x0a141e, "view does not mutate object")
            putpixeldata(data); assert(getpixel(0,0)==0x63141e, "placed pixels")
            assert(obj.load("movie","Cargo.toml")==1.25, "cached duration")
            assert(getpixel(0,0)==0x0a141e, "cache keeps original pixels")
            assert(obj.load("movie","Cargo.toml",0.55,1)==1.25, "explicit time")
            local view=getpixeldata(); assert(view[4]==77, "alpha flag true")
            assert(obj.load("movie","Cargo.toml",0.55,1)==1.25, "repeat time alpha")
            assert(obj.load("movie","Cargo.toml",0.55,0)==1.25, "alpha toggled")
            local view=getpixeldata(); assert(view[4]==255, "alpha flag false")
            assert(select('#',obj.load("movie","src/lib.rs",0.55))==0, "failed decode")
            assert(obj.w==0 and obj.h==0, "failure clears image")
            local old=obj.w
            assert(select('#',obj.load("movie","absent.avi"))==0 and obj.w==old, "absent path")
            assert(select('#',obj.load("movie",nil))==0 and obj.w==0, "missing path")
        "#;
        assert_eq!(
            evaluate_script_draw(body, &ctx, &ScriptDrawBudget::default()),
            Err(ScriptDrawError::NeedsMedia)
        );
        let budget = ScriptDrawBudget::default().with_movie_decoder(|path, time, alpha| {
            if path.ends_with("lib.rs") {
                return None;
            }
            assert!(path.ends_with("Cargo.toml"));
            CALLS.lock().unwrap().push((time.to_bits(), alpha));
            let alpha = if alpha { 77 } else { 255 };
            Some(ScriptMovie {
                pixels: Arc::new(ScriptPixels {
                    width: 2,
                    height: 1,
                    rgba: vec![10, 20, 30, alpha, 40, 50, 60, alpha],
                }),
                duration: 1.25,
            })
        });
        evaluate_script_draw(body, &ctx, &budget).unwrap();
        assert_eq!(
            *CALLS.lock().unwrap(),
            [
                (0.2_f64.to_bits(), false),
                (0.55_f64.to_bits(), true),
                (0.55_f64.to_bits(), false)
            ]
        );
        // Omitting the time argument selects the object's time.
        ctx.frame = 12;
        evaluate_script_draw(
            "assert(obj.load('movie','Cargo.toml')==1.25)",
            &ctx,
            &budget,
        )
        .unwrap();
        assert_eq!(CALLS.lock().unwrap().last().unwrap().0, 0.4_f64.to_bits());
    }

    #[test]
    fn getaudio_caches_file_reads_and_failed_opens_across_retries() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static OPENS: AtomicUsize = AtomicUsize::new(0);
        let mut ctx = context();
        ctx.module_dir = Some(Path::new(env!("CARGO_MANIFEST_DIR")));
        ctx.frame = 2;
        let body = r#"
            obj.frame=100; obj.framerate=1
            local t = {7}
            assert(select('#',getaudio(t,'absent.wav','pcm'))==0 and t[1]==7)
            assert(select('#',getaudio(t,'src\\lib.rs','pcm'))==0 and t[1]==7)
            local n,rate=getaudio(t,'Cargo.toml','pcm')
            assert(n==1 and rate==22050 and t[1]==1024)
            assert(obj.getaudio(t,'Cargo.toml','fourier')==1024)
        "#;
        assert_eq!(
            evaluate_script_draw(body, &ctx, &ScriptDrawBudget::default()),
            Err(ScriptDrawError::NeedsMedia)
        );
        let budget = ScriptDrawBudget::default().with_audio_decoder(|path, frame, fps| {
            OPENS.fetch_add(1, Ordering::Relaxed);
            assert_eq!(fps, 30.);
            if path.ends_with("lib.rs") {
                return None;
            }
            assert!(path.ends_with("Cargo.toml"));
            ScriptAudio::from_stereo(22050, &[frame as f32 / 64.; 2])
        });
        for _ in 0..2 {
            evaluate_script_draw(body, &ctx, &budget).unwrap();
        }
        assert_eq!(OPENS.load(Ordering::Relaxed), 2);
        for frame in 3..9 {
            ctx.frame = frame;
            evaluate_script_draw("getaudio({},'src/lib.rs','pcm')", &ctx, &budget).unwrap();
        }
        ctx.frame += 1;
        assert!(
            matches!(evaluate_script_draw("getaudio({},'src/lib.rs','pcm')", &ctx, &budget), Err(ScriptDrawError::Runtime(e)) if e.contains("load budget"))
        );
        assert_eq!(OPENS.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn getaudio_charges_the_same_fresh_budget_for_a_warm_spectrum() {
        let audio = Arc::new(ScriptAudio::from_stereo(48_000, &[0.; 8]).unwrap());
        let run = || {
            let budget = ScriptDrawBudget::default();
            budget.supply_audio(audio.clone());
            evaluate_script_draw(
                "getaudio({},'audiobuffer','spectrum',32)",
                &context(),
                &budget,
            )
            .unwrap();
            budget.remaining()
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn getaudio_repeats_short_blocks_and_scales_a_quarter_rate_tone() {
        let audio =
            ScriptAudio::from_stereo(48_000, &[0., 0., 0.5, 0.5, 0., 0., -0.5, -0.5]).unwrap();
        let budget = ScriptDrawBudget::default();
        budget.supply_audio(Arc::new(audio));
        evaluate_script_draw(
            r#"
            local n, rate, bins = getaudio(nil,'audiobuffer','fourier',1)
            assert(n==1024 and #bins==n and rate==48000)
            for i=1,n do assert(bins[i]==(i==513 and 24576 or 0)) end
            local s = {}
            assert(obj.getaudio(s,'audiobuffer','spectrum',32)==32)
            assert(s[29]==1225 and s[30]==9804 and s[31]==1225 and s[32]==0)
            local size, hz, bands = getaudio(nil,'audiobuffer','spectrum',5000)
            assert(size==1024 and #bands==size and hz==rate)
            assert(bands[919]==math.floor((9*12256+16*9192+14*6128+12*3064)/81))
        "#,
            &context(),
            &budget,
        )
        .unwrap();
    }

    #[test]
    fn getaudio_native_work_is_charged_even_for_small_tables() {
        let budget = ScriptDrawBudget::new(30_000);
        let audio = ScriptAudio::from_stereo(48_000, &[0.; 8]).unwrap();
        budget.supply_audio(Arc::new(audio));
        let body = "for i=1,100 do getaudio({},'audiobuffer','spectrum',1) end";
        assert_eq!(
            evaluate_script_draw(body, &context(), &budget),
            Err(ScriptDrawError::Budget)
        );
    }

    #[test]
    fn unsupported_apis_fail_the_evaluation_instead_of_inventing_values() {
        for body in [
            "obj.load(\"text.layout\",\"x\")",
            "obj.mes(\"hello\")",
            "mes('hello')",
            "getfont()",
        ] {
            let error = evaluate(body).unwrap_err();
            assert!(
                matches!(error, ScriptDrawError::Unsupported(ref api) if !api.is_empty()),
                "{body} -> {error:?}"
            );
        }
    }

    #[test]
    fn a_script_error_is_reported_as_runtime() {
        let error = evaluate("error('script broke')").unwrap_err();
        assert!(
            matches!(error, ScriptDrawError::Runtime(message) if message.contains("script broke"))
        );
    }

    #[test]
    fn the_budget_is_shared_and_a_runaway_script_spends_it() {
        let budget = ScriptDrawBudget::new(1000);
        let error = evaluate_script_draw("while true do end", &context(), &budget).unwrap_err();
        assert_eq!(error, ScriptDrawError::Budget);
        assert!(budget.remaining() <= 0);
        let error = evaluate_script_draw("obj.ox = 1", &context(), &budget).unwrap_err();
        assert_eq!(error, ScriptDrawError::Budget);
    }

    #[test]
    fn optional_file_probes_never_open_host_files_or_return_handles() {
        evaluate(
            r#"
            assert(require('io')==io and not io.popen and not io.lines and not io.read)
            assert(not io.input and not io.output and not io.write and not io.tmpfile)
            for _,path in ipairs({'settings.dat', '../missing', '/etc/hosts', 'plugin.dll'}) do
                for _,mode in ipairs({'r','rb','w','a','r+'}) do
                    local f,msg,code = io.open(path,mode)
                    assert(f==nil and msg=='Permission denied' and code==13)
                end
            end
            package.preload.curve = function()
                local f = io.open(obj.getinfo('script_path')..'options.dat')
                if not f then return function(t) return t*t end end
                error('unexpected file handle')
            end
            local ok,curve = pcall(require,'curve')
            assert(ok and curve(0.5)==0.25)
        "#,
        )
        .unwrap();
        assert!(matches!(
            evaluate("io.open(nil)"),
            Err(ScriptDrawError::Runtime(_))
        ));
    }

    #[test]
    fn script_paths_reject_mixed_separator_unc_prefixes() {
        for path in [
            "\\\\server\\share\\image.png",
            "//server/share/image.png",
            "\\/server/share/image.png",
            "/\\server/share/image.png",
        ] {
            assert!(unsafe_script_path(path), "{path}");
        }
        assert!(!unsafe_script_path("texture/dot.png"));
        assert!(!unsafe_script_path("C:\\pack\\texture\\dot.png"));
    }

    #[test]
    fn optional_module_probes_cannot_trap_errors_or_enable_dynamic_compilation() {
        evaluate(
            "assert(not xpcall and type(load) == 'function'); \
             assert(type(dofile)=='function' and not loadstring and not loadfile and not package.loadlib); \
             assert(not io.popen and not os and not debug and not _read_motion_module and not _allow_module_probes)",
        )
        .unwrap();
        for body in [
            "pcall(function() error('no') end)",
            "require = function() end; pcall(require,'anything')",
        ] {
            assert_eq!(
                evaluate(body).unwrap_err(),
                ScriptDrawError::Unsupported("pcall".into())
            );
        }
        let budget = ScriptDrawBudget::new(1000);
        let body = "package.preload.busy=function() while true do end end; pcall(require,'busy')";
        assert_eq!(
            evaluate_script_draw(body, &context(), &budget).unwrap_err(),
            ScriptDrawError::Budget
        );
        assert_eq!(budget.remaining(), 0);
        assert!(matches!(
            evaluate("package.preload.a=function() getpixel() end; pcall(require,'a')"),
            Err(ScriptDrawError::NeedsPixels { .. })
        ));
        // The bare `load` name is ExEdit's resource loader, not Lua's compiler.
        // An omitted type therefore produces a text resource and never executes
        // the string as code.
        let output = evaluate("assert(load(\"while true do end\")); draw()").unwrap();
        assert!(matches!(
            output.draws[0].resource,
            Some(ScriptResource::Text { .. })
        ));
    }

    #[test]
    fn package_cache_is_local_to_each_vm_and_tracks_loader_results() {
        let script = r#"
            assert(require('math')==math and require('package')==package)
            assert(not package.loaded.test)
            local n = 0
            package.preload.test=function(name)
                assert(name=='test'); n=n+1
                if n==1 then return false end
                if n==2 then package.loaded[name]={ n=n } end
            end
            local ok,v=pcall(require,'test'); assert(ok and v==false)
            local a=require('test'); assert(a.n==2 and a==package.loaded.test)
            assert(require('test')==a and n==2)
            package.loaded.test=nil
            assert(require('test')==true and n==3)
            package.path='../?.lua'; package.cpath='?.dll'
            local found,why=pcall(require,'optional_module')
            assert(not found and why:find('optional_module') and not package.loaded.optional_module)
            package.preload.optional_module=function() return 42 end
            assert(require('optional_module')==42)
        "#;
        evaluate(script).unwrap();
        evaluate(script).unwrap();
        for (body, reason) in [
            ("require('absent_module')", "absent_module"),
            ("pcall(require,'../outside')", "invalid AviUtl module name"),
            (
                "for i=1,9 do pcall(require,'absent') end",
                "too many Lua module loads",
            ),
            (
                "package.preload.a=function() require('a') end; pcall(require,'a')",
                "recursive Lua module load",
            ),
            (
                "package.preload.a=function() error('module failed') end; pcall(require,'a')",
                "module failed",
            ),
        ] {
            let err = evaluate(body).unwrap_err();
            assert!(
                matches!(&err, ScriptDrawError::Runtime(message) if message.contains(reason)),
                "{body}: {err:?}"
            );
        }
    }

    #[test]
    fn require_resolves_modules_from_the_script_directory() {
        let dir = std::env::temp_dir().join("freya-draw-test-module");
        let local = dir.join("local");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(dir.join("probe.lua"), b"return { value = 42 }").unwrap();
        let context = ScriptDrawContext {
            module_dir: Some(&local),
            ..context()
        };
        evaluate_script_draw(
            "package.path='../?.lua'; local ok,why=pcall(require,'probe'); assert(not ok and why:find('probe'))",
            &context,
            &ScriptDrawBudget::default(),
        ).unwrap();
        let context = ScriptDrawContext {
            module_root: Some(&dir),
            ..context
        };
        evaluate_script_draw(
            "local ok,probe = pcall(require,'probe'); assert(ok and probe.value == 42); \
             assert(probe == package.loaded.probe and require('probe') == probe)",
            &context,
            &ScriptDrawBudget::default(),
        )
        .unwrap();
    }

    #[test]
    fn animation_batch_keeps_one_random_stream_and_resets_on_scope_changes() {
        let mut batch = ScriptAnimationBatch::default();
        let budget = ScriptDrawBudget::default();
        let mut ctx = context();
        let first = "assert(not saved and math.random(0,32766)==41); saved=package";
        batch.evaluate(first, &ctx, &budget, None).unwrap();
        batch
            .evaluate(
                "assert(math.random(0,32766)==18467 and package==saved); math.randomseed(0)",
                &ctx,
                &budget,
                None,
            )
            .unwrap();
        batch
            .evaluate("assert(math.random(0,32766)==38)", &ctx, &budget, None)
            .unwrap();
        ctx.frame += 1;
        batch.evaluate(first, &ctx, &budget, None).unwrap();
        ctx.object_id += 1;
        batch.evaluate(first, &ctx, &budget, None).unwrap();
        ctx.totalframe += 1;
        batch.evaluate(first, &ctx, &budget, None).unwrap();
    }

    #[test]
    fn animation_batch_shares_native_copy_limits_with_escaped_pixel_views() {
        let mut batch = ScriptAnimationBatch::default();
        let budget = ScriptDrawBudget::for_raster();
        let ctx = context();
        let image = Arc::new(ScriptPixels {
            width: 1,
            height: 1,
            rgba: vec![10, 20, 30, 255],
        });
        batch
            .evaluate_with_image(
                "saved=getpixeldata()",
                &ctx,
                &budget,
                image.clone(),
                None,
                &[],
            )
            .unwrap();
        // Leave room for just one 4-byte copy without allocating a full-sized frame.
        let cached = batch.cached.as_mut().unwrap();
        let limit = CopyBudget::from_value(field(&mut cached.vm, cached.dispatch, "copy_budget"));
        limit.0.set(4);
        let error = batch
            .evaluate_with_image(
                "saved[1]=42; assert(saved[1]==42 and getpixel(0,0,'rgb')==10); putpixel(0,0,0,1)",
                &ctx,
                &budget,
                image.clone(),
                None,
                &[],
            )
            .unwrap_err();
        assert!(
            matches!(error, ScriptDrawError::Runtime(ref reason) if reason.contains("pixel copy budget")),
            "{error:?}"
        );
        assert_eq!(limit.0.get(), 0);
        assert_eq!(image.rgba, [10, 20, 30, 255]);
    }

    #[test]
    fn animation_batch_discards_invalid_or_exhausted_state_but_clears_failed_imports() {
        let mut batch = ScriptAnimationBatch::default();
        let budget = ScriptDrawBudget::default();
        let ctx = context();
        let failed = "package.preload.helper=function() error('broken') end; require('helper')";
        assert!(matches!(
            batch.evaluate(failed, &ctx, &budget, None),
            Err(ScriptDrawError::Runtime(_))
        ));
        batch.evaluate("package.preload.helper=function() return 5 end; saved=require('helper'); assert(saved==5)", &ctx, &budget, None).unwrap();
        let invalid = ScriptDrawContext {
            fps: 0.,
            ..context()
        };
        assert_eq!(
            batch.evaluate("", &invalid, &budget, None),
            Err(ScriptDrawError::InvalidInput)
        );
        let fresh = "assert(not saved and not package.loaded.helper); saved=1";
        batch.evaluate(fresh, &ctx, &budget, None).unwrap();
        assert_eq!(
            batch.evaluate(
                "while true do end",
                &ctx,
                &ScriptDrawBudget::new(1024),
                None
            ),
            Err(ScriptDrawError::Budget)
        );
        batch.evaluate(fresh, &ctx, &budget, None).unwrap();
    }

    #[test]
    fn animation_batch_uses_current_module_roots_even_for_cached_require() {
        let dir = std::env::temp_dir().join(format!("freya-draw-roots-{}", std::process::id()));
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(dir.join("probe.lua"), b"return 1").unwrap();
        std::fs::write(other.join("probe.lua"), b"return 2").unwrap();
        let mut batch = ScriptAnimationBatch::default();
        let budget = ScriptDrawBudget::default();
        let mut ctx = context();
        ctx.module_dir = Some(&dir);
        batch.evaluate(
            "saved=require; assert(saved('probe')==1); package.preload.shared=function() return 9 end; \
             for i=1,7 do assert(not pcall(require,'absent')) end",
            &ctx, &budget, None,
        ).unwrap();
        ctx.module_dir = Some(&other);
        batch
            .evaluate(
                "assert(require('probe')==1); package.loaded.probe=nil; \
             assert(saved('probe')==2 and require('shared')==9); \
             for i=1,6 do assert(not pcall(saved,'absent')) end",
                &ctx,
                &budget,
                None,
            )
            .unwrap();
        ctx.module_dir = None;
        batch
            .evaluate(
                "package.loaded.probe=nil; assert(not pcall(saved,'probe'))",
                &ctx,
                &budget,
                None,
            )
            .unwrap();
    }

    #[test]
    fn animation_entries_share_globals_modules_and_current_host_apis() {
        let dir = std::env::temp_dir().join(format!(
            "freya-draw-persistent-module-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("probe.lua"),
            b"load_count=(load_count or 0)+1; return {count=load_count, draw=obj.draw}",
        )
        .unwrap();
        let context = ScriptDrawContext {
            module_dir: Some(&dir),
            ..context()
        };
        let budget = ScriptDrawBudget::default();
        let mut batch = ScriptAnimationBatch::default();
        let mut eval = |body| batch.evaluate(body, &context, &budget, Some((10, 10)));
        eval("BatchShared={value=41}; obj.ox=99; assert(require('probe').count==1)").unwrap();
        let output = eval(
            "assert(BatchShared.value==41 and obj.ox==0); local m=require('probe'); \
             assert(m.count==1); BatchShared.value=42; m.draw(5,6)",
        )
        .unwrap();
        assert_eq!(output.draws[0].transform.ox, 5.0);
        eval("assert(BatchShared.value==42 and require('probe').count==1)").unwrap();
        assert!(matches!(
            eval("BatchShared.value=99; obj.getpixel(0,0)"),
            Err(ScriptDrawError::NeedsPixels { .. })
        ));
        eval("assert(BatchShared.value==99 and require('probe').count==1)").unwrap();
        ScriptAnimationBatch::default()
            .evaluate(
                "assert(BatchShared==nil and require('probe').count==1)",
                &context,
                &budget,
                Some((10, 10)),
            )
            .unwrap();
    }
}
