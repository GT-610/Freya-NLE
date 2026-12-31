use crate::exo::{script_check_values, script_track_values};
use crate::expression;
use crate::keyframe_document::{evaluate_resolved_track, parse_hex_color, resolve_track};
use crate::policy::{PlaybackMode, playback_mode, resolve_video_time};
use crate::project::{
    AudioPluginDocument, ClipDocument, EffectDocument, ExtraFields, LayerSettingDocument,
    ProjectDocument,
};
use crate::text_control::{TextBaseStyle, TextRun};
use crate::timeline::{bake_audio, bake_render};
use crate::types::{AudioBakeInput, AudioBakeOutput, RenderBakeInput};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

const FRAME_BUCKET_SIZE: i32 = 120;
const DEFAULT_SPEED_PERCENT: f32 = 100.0;

/// Error returned when a scene render plan cannot be built from a project snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SceneRenderPlanError {
    /// The requested scene does not exist in the project document.
    SceneNotFound(i32),
}

impl Display for SceneRenderPlanError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SceneNotFound(scene_id) => write!(formatter, "scene #{scene_id} does not exist"),
        }
    }
}

impl Error for SceneRenderPlanError {}

/// Rust-owned cached evaluator for one scene in a typed project document.
pub struct SceneRenderPlan {
    plan: BakePlan,
}

impl SceneRenderPlan {
    /// Builds the cached keyframe and timeline plan for one scene.
    pub fn from_document(
        document: &ProjectDocument,
        scene_id: i32,
    ) -> Result<Self, SceneRenderPlanError> {
        Ok(Self {
            plan: BakePlan::from_document(document, scene_id)?,
        })
    }

    /// The same mode applies to animation evaluation and deferred object scripts.
    pub fn set_exporting(&mut self, saving: bool) {
        self.plan.saving = saving;
    }

    /// Lets planned animation scripts measure text with the renderer's font stack.
    pub fn set_text_measure(&mut self, measure: Rc<dyn crate::exo::ScriptTextMeasure>) {
        self.plan.text_measure = Some(measure);
    }

    /// Evaluates active render and audio layers at an absolute scene frame.
    pub fn evaluate(&mut self, current_frame: i32) -> SceneFramePlan {
        self.plan.compute_frame(EvaluationKey { current_frame })
    }

    /// Skip hidden visual layers before running their scripts. Audio, control
    /// objects and cross-layer expression references keep their scene semantics.
    pub fn evaluate_visible(
        &mut self,
        current_frame: i32,
        hidden_layers: &[i32],
    ) -> SceneFramePlan {
        self.plan
            .compute_output(EvaluationKey { current_frame }, hidden_layers)
    }

    /// Resolve the selected clip's expression readouts without running scripts,
    /// decoding media or constructing a render plan for every inactive clip.
    pub fn script_inspector_expressions(
        document: &ProjectDocument,
        clip: &ClipDocument,
        relative_frame: i32,
    ) -> BTreeMap<usize, BTreeMap<String, f64>> {
        let Some(scene) = document
            .scenes
            .iter()
            .find(|scene| scene.id == clip.scene_id)
        else {
            return BTreeMap::new();
        };
        let current_frame = clip.start.saturating_add(relative_frame);
        let clips: Vec<_> = document
            .clips
            .iter()
            .filter(|other| {
                other.scene_id == scene.id
                    && (other.id == clip.id
                        || (other.start <= current_frame
                            && current_frame < other.start.saturating_add(other.duration)))
            })
            .map(|other| CachedClip::from_document(other, scene.fps))
            .collect();
        let Some(index) = clips.iter().position(|item| item.clip_id == clip.id) else {
            return BTreeMap::new();
        };
        let settings = scene
            .layer_settings
            .iter()
            .map(|s| (s.layer, LayerSetting::from_document(s)))
            .collect();
        let inputs = ExpressionScene {
            clips: &clips,
            active: None,
            current_frame,
            layer_settings: &settings,
            remaining: Some(&std::cell::Cell::new(100_000)),
        };
        let mut values = BTreeMap::new();
        let mut cache = HashMap::new();
        for (i, effect) in clips[index].effects.iter().enumerate() {
            if !effect.enabled
                || !matches!(effect.id.as_str(), "aviutl_script" | "aviutl_anm_script")
            {
                continue;
            }
            for name in effect
                .expressions
                .keys()
                .filter(|name| name.starts_with("track"))
            {
                let mut resolution = Resolution {
                    visiting: HashSet::new(),
                    cache: &mut cache,
                };
                if let Some(value) = inputs.resolve(index, i, name, &mut resolution)
                    && value.is_finite()
                {
                    values
                        .entry(i)
                        .or_insert_with(BTreeMap::new)
                        .insert(name.clone(), value);
                }
            }
        }
        values
    }

    /// Returns the number of effects cached by this plan.
    pub fn effect_count(&self) -> usize {
        self.plan.effect_count
    }
}

/// Fully evaluated state needed to render and mix one scene frame.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneFramePlan {
    pub frame: i32,
    pub layers: Vec<RenderLayerPlan>,
    pub audio: Vec<AudioLayerPlan>,
    pub camera: Option<CameraRenderPlan>,
    /// Animations the planner refused because the shared frame script budget was
    /// exhausted. Export must fail rather than encode the incomplete picture.
    pub omitted_animation: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraRenderPlan {
    pub position_x: f32,
    pub position_y: f32,
    pub position_z: f32,
    pub target_x: f32,
    pub target_y: f32,
    pub target_z: f32,
    pub roll_degrees: f32,
    pub field_of_view_degrees: f32,
}

/// Bound for one evaluated parameter before the `f64` to `f32` cast.
///
/// Far outside anything the interface can set, but small enough that the cast
/// cannot overflow to infinity.
pub(crate) const MAX_EVALUATED_VALUE: f64 = 1.0e30;

/// Evaluated transform values for a render layer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EvaluatedTransform {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub rotation_x: f32,
    pub rotation_y: f32,
    pub rotation_z: f32,
    pub scale_percent: f32,
    pub opacity: f32,
    /// Aspect ratio from the standard drawing: `-1.0..=1.0`, positive squeezes
    /// horizontally and negative squeezes vertically, 0 leaves it alone.
    ///
    /// These are the units AviUtl2's Lua reference documents for `obj.aspect`
    /// and the ones the compositor's `LayerTransform` already computed with
    /// (`1.0 + aspect` / `1.0 - aspect`), so the value travels without a second
    /// conversion. A percentage here would make the twice-converted default of
    /// 100 stretch every object 101x wide.
    pub aspect: f32,
    /// Pivot the object rotates and scales around (`cx`/`cy`/`cz`).
    pub pivot_x: f32,
    pub pivot_y: f32,
    pub pivot_z: f32,
}

impl Default for EvaluatedTransform {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            rotation_x: 0.0,
            rotation_y: 0.0,
            rotation_z: 0.0,
            scale_percent: 100.0,
            opacity: 1.0,
            aspect: 0.0,
            pivot_x: 0.0,
            pivot_y: 0.0,
            pivot_z: 0.0,
        }
    }
}

/// Parameters for one enabled effect after keyframe evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct EvaluatedEffect {
    pub effect_index: usize,
    pub id: String,
    pub params: BTreeMap<String, Value>,
    /// When this effect is a filter inherited from an active グループ制御, the
    /// owning clip index and the effect's index in that clip. `effect_index` is
    /// then only the merge position in the target's effect list.
    pub group_source: Option<(usize, usize)>,
}

/// Kind of media source attached to a render layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
}

/// Evaluated media playback state. Video time is resolved once source FPS is known.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaPlaybackPlan {
    pub kind: MediaKind,
    pub path: String,
    pub relative_frame: i32,
    pub direct_mode: bool,
    pub start_frame: f64,
    pub direct_frame: f64,
    pub speed_percent: f64,
    pub opacity: f32,
    fallback_fps: f64,
}

impl MediaPlaybackPlan {
    /// Resolves the requested source timestamp using decoder metadata when available.
    pub fn timestamp_seconds(&self, source_fps: f64) -> f64 {
        if self.kind == MediaKind::Image {
            return 0.0;
        }
        let source_fps = if source_fps.is_finite() && source_fps > 0.0 {
            source_fps
        } else {
            self.fallback_fps
        };
        resolve_video_time(
            self.relative_frame,
            source_fps,
            self.direct_mode,
            self.direct_frame,
            self.start_frame,
            self.speed_percent,
        )
    }
}

/// Evaluated visual state for one active timeline clip.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderLayerPlan {
    pub clip_id: i32,
    pub clip_type: String,
    pub timeline_layer: i32,
    pub start_frame: i32,
    pub duration_frames: i32,
    pub relative_frame: i32,
    pub clip_by_upper_object: bool,
    pub transform: EvaluatedTransform,
    pub effects: Vec<EvaluatedEffect>,
    pub media: Option<MediaPlaybackPlan>,
    pub shape: Option<ShapeRenderPlan>,
    pub text: Option<TextRenderPlan>,
    pub procedural: Option<ProceduralObjectRenderPlan>,
    pub nested_scene: Option<NestedSceneRenderPlan>,
    pub script: Option<ScriptRenderPlan>,
    /// Only present when an animation needs the decoded object image.
    pub animation: Option<Box<AnimationRasterPlan>>,
}

/// Visual prefix through the last script requiring CPU pixels. Earlier visual
/// passes must run on the same image; their transforms are already baked.
#[derive(Debug, Clone, PartialEq)]
pub struct AnimationRasterPlan {
    pub scripts: Vec<AnimationStep>,
    group: [f64; 16],
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnimationStateStep {
    pub script: ScriptRenderPlan,
    pub size: Option<(u32, u32)>,
    /// A failed Lua entry may already have written globals. Its visual output
    /// must still be ignored, just as it was during planning.
    pub failed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnimationStep {
    pub script: ScriptRenderPlan,
    /// Reproduce a planned visual pass without applying its transform twice.
    pub replay: bool,
    /// Globals written since the previous visual step, in stack order. Their
    /// transforms are already baked; replaying them needs no image copy.
    pub state_prefix: Vec<AnimationStateStep>,
    /// Discard any Lua state from before this prefix (invalid or exhausted entry).
    pub reset_state: bool,
}

impl AnimationStep {
    pub fn effect_index(&self) -> usize {
        self.script.options.effect_index
    }
}

impl AnimationRasterPlan {
    /// Offsets originate in object space. The baked placement already includes
    /// the group translation and layer nudge, so only map the direction vector.
    pub fn transform_delta(&self, mut delta: EvaluatedTransform) -> EvaluatedTransform {
        let [x, y, z] = [delta.x, delta.y, delta.z].map(f64::from);
        [delta.x, delta.y, delta.z] = [0, 1, 2]
            .map(|i| (self.group[i] * x + self.group[i + 4] * y + self.group[i + 8] * z) as f32);
        delta
    }
}

/// One ExEdit script bound to a clip, ready to evaluate for a frame.
///
/// The importer keeps the script's body, its parameter values, and the module roots
/// ExEdit's `package.path` searches on the clip's own effect; the bake copies them here
/// with the frame's timing so the preview worker can run the script and rasterize its
/// draws.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptRenderPlan {
    pub options: crate::exo::ScriptOptions,
    pub saving: bool,
    /// Display name of the script entry, for error reports.
    pub script_name: String,
    /// The Lua body, decoded.
    pub body: String,
    /// Trackbar values by Lua name, evaluated at this frame.
    pub tracks: Vec<(String, f64)>,
    /// Checkbox values by Lua name.
    pub checks: Vec<(String, bool)>,
    /// The `--param` block, verbatim.
    pub param: Option<String>,
    /// The `--dialog` values with defaults folded in, as ExEdit stores them.
    pub dialog: Option<String>,
    /// The script file's directory, for `require`.
    pub module_dir: Option<String>,
    /// The package's script root, for `require`.
    pub module_root: Option<String>,
    /// The code page of classic modules in this package.
    pub module_code_page: Option<i64>,
    pub screen: (i32, i32),
    pub fps: f64,
    pub layer: i32,
    pub object_id: i64,
    pub frame: i32,
    pub totalframe: i32,
    /// The object's evaluated standard-drawing outputs, for `obj.getvalue`.
    pub base: Option<crate::exo::ScriptBaseValues>,
    /// The scene camera covering this layer, for `obj.getoption("camera_param")`.
    pub camera: Option<crate::exo::ScriptCamera>,
    /// The object image's pixels for the pixel APIs' retry pass, set by the rasterizer
    /// when the first pass asked for them.
    pub pixels: Option<crate::exo::ScriptPixels>,
}

impl ScriptRenderPlan {
    /// Rebuild a previously evaluated entry's Lua globals before animation
    /// raster replay. Its visual output is already represented in the plan.
    pub fn evaluate_animation_entry(
        &self,
        batch: &mut crate::exo::ScriptAnimationBatch,
        budget: &crate::exo::ScriptDrawBudget,
        size: Option<(u32, u32)>,
    ) -> Result<crate::exo::ScriptDrawOutput, crate::exo::ScriptDrawError> {
        batch.evaluate(&self.body, &self.context(), budget, size)
    }

    /// Worker replay: the initial animation, a later object read, and the
    /// composited screen at each frame read are distinct pixel sources.
    pub fn evaluate_raster(
        &self,
        budget: &crate::exo::ScriptDrawBudget,
        image: Option<Arc<crate::exo::ScriptPixels>>,
        retry: Option<Arc<crate::exo::ScriptPixels>>,
        frames: &[Arc<crate::exo::ScriptPixels>],
    ) -> Result<crate::exo::ScriptDrawOutput, crate::exo::ScriptDrawError> {
        let mut context = self.context();
        if retry.is_some() || image.is_some() {
            context.pixels = None;
        }
        let input = image.map_or(
            crate::exo::ScriptInput::Custom,
            crate::exo::ScriptInput::Decoded,
        );
        let rasters = crate::exo::RasterInputs {
            object: retry,
            frames,
        };
        crate::exo::evaluate_with_rasters(&self.body, &context, budget, input, rasters)
    }

    /// Replay an animation entry inside the ordered Lua state used by its
    /// animation prefix. `image` is the current object at this point in that
    /// prefix; later pixel reads may also use the retry and frame snapshots.
    pub fn evaluate_animation_batch(
        &self,
        batch: &mut crate::exo::ScriptAnimationBatch,
        budget: &crate::exo::ScriptDrawBudget,
        image: Arc<crate::exo::ScriptPixels>,
        retry: Option<Arc<crate::exo::ScriptPixels>>,
        frames: &[Arc<crate::exo::ScriptPixels>],
    ) -> Result<crate::exo::ScriptDrawOutput, crate::exo::ScriptDrawError> {
        let mut context = self.context();
        context.pixels = None;
        batch.evaluate_with_image(&self.body, &context, budget, image, retry, frames)
    }

    /// Runs the script for this frame in the shared sandbox.
    pub fn evaluate(
        &self,
        budget: &crate::exo::ScriptDrawBudget,
    ) -> Result<crate::exo::ScriptDrawOutput, crate::exo::ScriptDrawError> {
        crate::exo::evaluate_script_draw(&self.body, &self.context(), budget)
    }

    /// The evaluation context for this frame; `evaluate` and the pixel retry share it.
    fn context(&self) -> crate::exo::ScriptDrawContext<'_> {
        crate::exo::ScriptDrawContext {
            options: self.options.clone(),
            saving: self.saving,
            base: self.base.as_ref(),
            camera: self.camera,
            script_name: self.script_name.clone(),
            pixels: self.pixels.clone(),
            module_dir: self.module_dir.as_deref().map(std::path::Path::new),
            module_root: self.module_root.as_deref().map(std::path::Path::new),
            module_encoding: self
                .module_code_page
                .and_then(crate::exo::TextEncoding::from_legacy_code_page),
            tracks: &self.tracks,
            checks: &self.checks,
            param: self.param.as_deref(),
            dialog: self.dialog.as_deref(),
            frame: self.frame,
            totalframe: self.totalframe,
            fps: self.fps,
            screen: self.screen,
            // The plan already carries ExEdit's 1-based UI layer.
            layer: self.layer,
            object_id: self.object_id,
        }
    }
}

/// Evaluated playback state for a scene object embedded in another scene.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NestedSceneRenderPlan {
    pub target_scene_id: i32,
    pub target_frame: i32,
    /// Unclamped child-frame position, before integer frame sampling.
    pub target_position: f64,
    pub speed: f64,
    pub opacity: f32,
}

/// Procedural shape family used by AviQtl's built-in `rect` object.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ShapeKind {
    #[default]
    Polygon,
    Star,
    Pie,
    Arc,
    Donut,
}

/// Gradient mode used by a procedural shape fill.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ShapeGradientKind {
    #[default]
    Linear,
    Radial,
}

/// Straight-alpha color evaluated from an AviQtl color parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbaColor {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}

/// Fully evaluated parameters for AviQtl's built-in procedural shape object.
#[derive(Debug, Clone, PartialEq)]
pub struct ShapeRenderPlan {
    pub kind: ShapeKind,
    pub width: f32,
    pub height: f32,
    pub sides: u32,
    pub sweep_degrees: f32,
    pub corner_radius: f32,
    pub inner_radius_percent: f32,
    pub rotation_degrees: f32,
    pub normalize_vertices: bool,
    pub even_sides_half_step: bool,
    pub edge_padding: f32,
    pub fill_color: RgbaColor,
    pub use_gradient: bool,
    pub gradient_color: RgbaColor,
    pub gradient_kind: ShapeGradientKind,
    pub stroke_color: RgbaColor,
    pub stroke_width: f32,
    pub dash_length: f32,
    pub dash_space: f32,
    pub opacity: f32,
}

/// Horizontal alignment used by AviQtl's built-in text object.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TextAlignment {
    Left,
    Right,
    #[default]
    Center,
    Justify,
}

/// Fully evaluated parameters for AviQtl's built-in text object.
#[derive(Debug, Clone, PartialEq)]
pub struct TextRenderPlan {
    /// The raw content, control characters included. Layout uses `runs`.
    pub content: String,
    /// Styled runs after control characters. When `runs_authoritative` is set
    /// the renderer draws only these runs, even when the list is empty because
    /// a `<c>` directive cleared the text; otherwise it falls back to `content`.
    pub runs: Vec<TextRun>,
    pub runs_authoritative: bool,
    pub font_family: String,
    pub font_size: f32,
    pub bold: bool,
    pub italic: bool,
    pub letter_spacing: f32,
    pub line_spacing: f32,
    pub alignment: TextAlignment,
    pub color: RgbaColor,
    pub outline_enabled: bool,
    pub outline_color: RgbaColor,
    pub outline_width: f32,
    pub shadow_enabled: bool,
    pub shadow_color: RgbaColor,
    pub shadow_offset_x: f32,
    pub shadow_offset_y: f32,
    pub background_enabled: bool,
    pub background_color: RgbaColor,
    pub background_radius: f32,
    pub background_padding_x: f32,
    pub background_padding_y: f32,
    pub opacity: f32,
}

/// CPU-rasterized custom object that mirrors one of the Qt Canvas implementations.
#[derive(Debug, Clone, PartialEq)]
pub enum ProceduralObjectRenderPlan {
    TrackLine(TrackLineRenderPlan),
    ParticleField(ParticleFieldRenderPlan),
    RadialLines(RadialLinesRenderPlan),
    LensFlare(LensFlareRenderPlan),
}

impl ProceduralObjectRenderPlan {
    pub fn opacity(&self) -> f32 {
        match self {
            Self::TrackLine(plan) => plan.opacity,
            Self::ParticleField(plan) => plan.opacity,
            Self::RadialLines(plan) => plan.opacity,
            Self::LensFlare(plan) => plan.opacity,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrackLineRenderPlan {
    pub width: f32,
    pub height: f32,
    pub start_x: f32,
    pub start_y: f32,
    pub end_x: f32,
    pub end_y: f32,
    pub line_width: f32,
    pub dash_length: f32,
    pub dash_space: f32,
    pub arrow: bool,
    pub color: RgbaColor,
    pub opacity: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParticleFieldRenderPlan {
    pub width: f32,
    pub height: f32,
    pub count: u32,
    pub speed: f32,
    pub particle_size: f32,
    pub spread: f32,
    pub seed: i32,
    pub color: RgbaColor,
    pub opacity: f32,
    pub relative_frame: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RadialLinesRenderPlan {
    pub width: f32,
    pub height: f32,
    pub line_count: u32,
    pub min_length: f32,
    pub max_length: f32,
    pub thickness: f32,
    pub randomness: f32,
    pub center_x: f32,
    pub center_y: f32,
    pub spin_speed: f32,
    pub seed: i32,
    pub color: RgbaColor,
    pub opacity: f32,
    pub relative_frame: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LensFlareRenderPlan {
    pub width: f32,
    pub height: f32,
    pub center_x: f32,
    pub center_y: f32,
    pub radius: f32,
    pub strength: f32,
    pub ghosts: u32,
    pub color: RgbaColor,
    pub opacity: f32,
}

/// Position and identity of an audio clip inside an embedded scene.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NestedAudioTiming {
    pub instance_key: u64,
    /// Continuous position in the clip's own scene, in that scene's frames.
    pub frame: f64,
    pub fps: f64,
    /// Change in scene time for one unit of root timeline time.
    pub rate: f64,
    /// Active interval within the current root timeline frame, in [0, 1].
    pub start_fraction: f64,
    pub end_fraction: f64,
}

/// Evaluated audio state for one active audio or video clip.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioLayerPlan {
    pub clip_id: i32,
    pub nested_timing: Option<NestedAudioTiming>,
    pub source_path: Option<String>,
    pub start_frame: i32,
    pub duration_frames: i32,
    pub source_start_time: f32,
    pub playback_speed: f32,
    pub direct_time: f32,
    pub volume: f32,
    pub master_volume: f32,
    pub pan: f32,
    pub fade_in_seconds: f32,
    pub fade_out_seconds: f32,
    pub mute: bool,
    pub solo: bool,
    pub limiter: bool,
    pub direct_mode: bool,
    pub plugins: Vec<EvaluatedAudioPlugin>,
}

/// One enabled or bypassed audio-plugin instance with parameters evaluated for this frame.
#[derive(Debug, Clone, PartialEq)]
pub struct EvaluatedAudioPlugin {
    pub id: String,
    pub enabled: bool,
    pub params: BTreeMap<String, Value>,
    pub extra: ExtraFields,
}

fn payload(value: &Value) -> &Value {
    value
        .as_object()
        .filter(|object| object.contains_key("$aviqtlType"))
        .and_then(|object| object.get("value"))
        .unwrap_or(value)
}

pub(crate) fn numeric_value(value: &Value) -> Option<f64> {
    let value = payload(value);
    value
        .as_f64()
        .or_else(|| value.as_bool().map(|value| if value { 1.0 } else { 0.0 }))
}

fn qt_double(value: Option<&Value>) -> f64 {
    value.and_then(qt_number).unwrap_or(0.0)
}

fn qt_number(value: &Value) -> Option<f64> {
    numeric_value(value).or_else(|| payload(value).as_str()?.parse().ok())
}

fn qt_bool(value: Option<&Value>, fallback: bool) -> bool {
    let Some(value) = value.map(payload) else {
        return fallback;
    };
    if let Some(value) = value.as_bool() {
        return value;
    }
    if let Some(value) = value.as_f64() {
        return value != 0.0;
    }
    match value.as_str() {
        Some("true" | "1") => true,
        Some("false" | "0" | "") => false,
        Some(_) => true,
        None => false,
    }
}

fn point_value(point: &Value) -> Option<&Value> {
    point.as_object().and_then(|point| point.get("value"))
}

#[derive(Clone, Debug, PartialEq)]
struct ResolvedTrack {
    fallback: Value,
    points: Arc<[Value]>,
    numeric: bool,
}

impl ResolvedTrack {
    fn from_document_track(track: &Value, fallback: Value, duration: i32) -> Self {
        let points = resolve_track(track, &fallback, duration);
        let numeric = points
            .iter()
            .all(|point| point_value(point).and_then(numeric_value).is_some());
        Self {
            fallback,
            points: points.into(),
            numeric,
        }
    }

    fn evaluate(&self, frame: i32) -> Value {
        evaluate_resolved_track(&self.points, frame, &self.fallback)
    }
}

#[derive(Debug, Default, PartialEq)]
struct CachedEffect {
    id: String,
    /// The document's display name, which `Effect.Param` references match.
    name: String,
    enabled: bool,
    known: bool,
    fps: f64,
    params: BTreeMap<String, Value>,
    extra: ExtraFields,
    tracks: BTreeMap<String, ResolvedTrack>,
    all_keys: Vec<String>,
    numeric_track_count: usize,
    last_numeric_frame: Option<i32>,
    numeric_values: BTreeMap<String, f64>,
    /// Values an expression resolved to for the current frame, keyed by the
    /// parameter the expression is stored on.
    resolved_expressions: BTreeMap<String, f64>,
    /// Per-parameter reference expressions stored separately from the value,
    /// so the numeric fallback survives when an expression cannot resolve.
    expressions: BTreeMap<String, String>,
}

impl CachedEffect {
    fn from_document(effect: &EffectDocument, duration: i32, fps: f64) -> Self {
        let params = effect
            .params
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut all_keys: BTreeSet<String> = params.keys().cloned().collect();
        all_keys.insert("time".to_owned());
        let mut tracks = BTreeMap::new();
        if let Some(keyframes) = &effect.keyframes {
            for (name, track) in keyframes {
                all_keys.insert(name.clone());
                let fallback = params.get(name).cloned().unwrap_or(Value::Null);
                tracks.insert(
                    name.clone(),
                    ResolvedTrack::from_document_track(track, fallback, duration),
                );
            }
        }
        let numeric_track_count = tracks.values().filter(|track| track.numeric).count();
        let expressions = expressions_from_extra(&effect.extra);
        Self {
            id: effect.id.clone(),
            name: effect.name.clone(),
            enabled: effect.enabled,
            known: true,
            fps,
            params,
            extra: effect.extra.clone(),
            tracks,
            all_keys: all_keys.into_iter().collect(),
            numeric_track_count,
            last_numeric_frame: None,
            numeric_values: BTreeMap::new(),
            resolved_expressions: BTreeMap::new(),
            expressions,
        }
    }

    fn from_audio_plugin(plugin: &AudioPluginDocument, duration: i32, fps: f64) -> Self {
        let params = plugin
            .params
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut all_keys: BTreeSet<String> = params.keys().cloned().collect();
        let mut tracks = BTreeMap::new();
        if let Some(keyframes) = &plugin.keyframes {
            for (name, track) in keyframes {
                all_keys.insert(name.clone());
                let fallback = params.get(name).cloned().unwrap_or(Value::Null);
                tracks.insert(
                    name.clone(),
                    ResolvedTrack::from_document_track(track, fallback, duration),
                );
            }
        }
        let numeric_track_count = tracks.values().filter(|track| track.numeric).count();
        Self {
            id: plugin.id.clone(),
            name: String::new(),
            enabled: plugin.enabled,
            known: true,
            fps,
            params,
            extra: plugin.extra.clone(),
            tracks,
            all_keys: all_keys.into_iter().collect(),
            numeric_track_count,
            last_numeric_frame: None,
            numeric_values: BTreeMap::new(),
            resolved_expressions: BTreeMap::new(),
            expressions: BTreeMap::new(),
        }
    }

    fn prepare_numeric(&mut self, frame: i32) {
        if self.last_numeric_frame == Some(frame) {
            return;
        }
        self.numeric_values.clear();
        self.resolved_expressions.clear();
        self.last_numeric_frame = Some(frame);
        if self.numeric_track_count == 0 {
            return;
        }
        for (name, track) in &self.tracks {
            if !track.numeric {
                continue;
            }
            let value = numeric_value(&track.evaluate(frame)).unwrap_or(0.0);
            self.numeric_values.insert(name.clone(), value);
        }
    }

    fn value(&self, name: &str, frame: i32) -> Value {
        if name == "time" {
            return Value::from(frame);
        }
        if let Some(value) = self.resolved_expressions.get(name) {
            return Value::from(*value);
        }
        self.expression_value(name, frame, self.raw_value(name, frame))
    }

    fn raw_value(&self, name: &str, frame: i32) -> Value {
        if let Some(value) = self.numeric_values.get(name) {
            Value::from(*value)
        } else if let Some(track) = self.tracks.get(name) {
            track.evaluate(frame)
        } else {
            self.params.get(name).cloned().unwrap_or(Value::Null)
        }
    }

    /// Seconds from the start of the object, which both expression paths use.
    fn time_seconds(&self, frame: i32) -> f64 {
        if self.fps > 0.0 {
            f64::from(frame) / self.fps
        } else {
            0.0
        }
    }

    /// The stored expression for `name`, without its leading `=`.
    fn expression_source(&self, name: &str) -> Option<&str> {
        if let Some(expression) = self.expressions.get(name) {
            return Some(expression);
        }
        // Imported projects may carry the AviUtl 1.x form, an `=` expressed
        // directly in the parameter value.
        let Value::String(expression) = self.params.get(name)? else {
            return None;
        };
        expression::is_expression(expression).then(|| &expression[1..])
    }

    fn expression_names(&self) -> Vec<String> {
        let mut names = self.expressions.keys().cloned().collect::<BTreeSet<_>>();
        names.extend(
            self.params
                .iter()
                .filter(|(_, value)| {
                    matches!(value, Value::String(expression) if expression::is_expression(expression))
                })
                .map(|(name, _)| name.clone()),
        );
        names.into_iter().collect()
    }

    /// The frame value without applying the expression, so `$` and sibling
    /// references read real numbers instead of recursing into the expression.
    fn raw_numeric(&self, name: &str, frame: i32) -> Option<f64> {
        numeric_value(&self.raw_value(name, frame))
    }

    /// Applies an AviUtl `=expression` stored for `name` on top of the keyframe
    /// value, which is what ExEdit exposes to the expression as `value`.
    fn expression_value(&self, name: &str, frame: i32, base: Value) -> Value {
        let Some(Value::String(expression)) = self.params.get(name) else {
            return base;
        };
        if !expression::is_expression(expression) {
            return base;
        }
        let current = numeric_value(&base).unwrap_or(0.0);
        let time_seconds = self.time_seconds(frame);
        match expression::evaluate(&expression[1..], time_seconds, 0, current) {
            Some(value) => Value::from(value),
            // A broken expression keeps the literal fallback rather than
            // dropping the parameter to zero.
            None => base,
        }
    }

    fn float(&self, name: &str, frame: i32) -> f32 {
        // A JSON number is an `f64`, so a hand-edited `1e300` is valid input but
        // becomes `inf` once cast. The compositor cannot use that, so the value
        // is bounded before the cast rather than poisoning the frame.
        qt_double(Some(&self.value(name, frame))).clamp(-MAX_EVALUATED_VALUE, MAX_EVALUATED_VALUE)
            as f32
    }

    fn float_or(&self, name: &str, fallback: f32, frame: i32) -> f32 {
        if !self.params.contains_key(name) && !self.tracks.contains_key(name) {
            return fallback;
        }
        self.float(name, frame)
    }

    /// Resolves a boolean parameter, which an expression can also produce.
    fn flag_or(&self, name: &str, fallback: bool, frame: i32) -> bool {
        if !self.params.contains_key(name) && !self.tracks.contains_key(name) {
            return fallback;
        }
        qt_bool(Some(&self.value(name, frame)), fallback)
    }
}

#[derive(Debug, Default, PartialEq)]
struct CachedClip {
    clip_id: i32,
    layer: i32,
    start_frame: i32,
    duration_frames: i32,
    end_frame: i32,
    midpoints: Arc<[i32]>,
    clip_by_upper_object: bool,
    group: Option<i32>,
    clip_type: String,
    audio_plugins: Vec<CachedEffect>,
    effects: Vec<CachedEffect>,
}

#[derive(Debug, Clone, Copy)]
struct EvaluatedGroupControl {
    clip_index: usize,
    layer: i32,
    layer_count: i32,
    x: f64,
    y: f64,
    z: f64,
    scale: f64,
    rotation_x: f64,
    rotation_y: f64,
    rotation_z: f64,
    opacity: f32,
    /// ExEdit's 上位グループ制御の影響を受ける checkbox. When off, this control
    /// blocks group controls above it for the layers it covers.
    inherits_upper: bool,
    /// The clip group the control belongs to (None = ungrouped).
    group: Option<i32>,
    /// 同じグループのオブジェクトを対象にする: when on, only objects in the same
    /// group are targeted (ungrouped controls target ungrouped objects).
    same_group_only: bool,
}

impl CachedClip {
    fn script_stack(&self) -> Arc<crate::exo::ScriptStack> {
        // The importer stores [drawing, effects..., object]. Lua indexes
        // [object, effects..., drawing], including disabled and native slots.
        let mut entries: Vec<_> = self.effects.iter().enumerate().collect();
        entries.sort_by_key(|(_, effect)| {
            if effect.id == self.clip_type {
                0
            } else if effect.id == "transform" {
                2
            } else {
                1
            }
        });
        let mut stack = crate::exo::ScriptStack {
            positions: vec![0; entries.len()],
            midpoints: Arc::clone(&self.midpoints),
            ..Default::default()
        };
        for (position, (index, effect)) in entries.into_iter().enumerate() {
            stack.positions[index] = position;
            if effect.enabled {
                stack.enabled.push(position);
            }
            let name = match effect.id.as_str() {
                "aviutl_anm_script" | "aviutl_script" | "aviutl.exo.placeholder" => {
                    effect.params.get("exoScript").and_then(Value::as_str)
                }
                _ => None,
            };
            stack.names.push(name.unwrap_or_default().to_owned());
        }
        Arc::new(stack)
    }

    fn from_document(clip: &ClipDocument, fps: f64) -> Self {
        let audio_plugins = clip
            .audio_plugins
            .iter()
            .map(|plugin| CachedEffect::from_audio_plugin(plugin, clip.duration, fps))
            .collect();
        let effects = clip
            .effects
            .iter()
            .map(|effect| CachedEffect::from_document(effect, clip.duration, fps))
            .collect();
        Self {
            clip_id: clip.id,
            layer: clip.layer,
            start_frame: clip.start,
            duration_frames: clip.duration,
            end_frame: clip.start.saturating_add(clip.duration.max(0)),
            midpoints: crate::midpoint::sanitize(
                crate::midpoint::read_midpoints(&clip.extra),
                clip.duration,
            )
            .frames()
            .into(),
            clip_by_upper_object: clip.clip_by_upper_object,
            group: clip.group,
            clip_type: clip.clip_type.clone(),
            audio_plugins,
            effects,
        }
    }
}

/// Reads the `expressions` map an effect carries alongside its values.
fn expressions_from_extra(extra: &ExtraFields) -> BTreeMap<String, String> {
    extra
        .get("expressions")
        .and_then(Value::as_object)
        .map(|expressions| {
            expressions
                .iter()
                .filter_map(|(name, value)| {
                    value.as_str().map(|value| (name.clone(), value.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Resolves the reference expressions of every active clip for one frame.
///
/// AviUtl2 lets a parameter read other parameters by name: a bare `X` is
/// another parameter of the same effect, `ぼかし.範囲` another effect of the same
/// object, `above.X` / `layer1.X` / `レイヤー名.X` the same effect on another
/// layer, and `$` the parameter's own name. References become numbers and the
/// rest of the expression is evaluated by the existing Lua path, so both
/// expression styles share one evaluator.
fn resolve_scene_expressions(
    clips: &mut [CachedClip],
    active: &[usize],
    current_frame: i32,
    layer_settings: &BTreeMap<i32, LayerSetting>,
) {
    if clips.is_empty() || active.is_empty() {
        return;
    }
    // One allowance for the whole frame, shared by every reference expression.
    // Without it a long reference chain recurses without a native stack bound
    // and a project with many expressions can consume unbounded CPU per frame.
    // Keep a single frame's expression work bounded while allowing large
    // projects with many animated parameters to evaluate all of them. A
    // single expression is still capped by the Lua evaluator's own budget.
    let remaining = std::cell::Cell::new(1_000_000);
    let scene = ExpressionScene {
        remaining: Some(&remaining),
        clips,
        active: Some(active),
        current_frame,
        layer_settings,
    };
    let mut cache: HashMap<(usize, usize, String), Option<f64>> = HashMap::new();
    let mut resolved = Vec::new();
    for &clip_index in active {
        let Some(clip) = scene.clips.get(clip_index) else {
            continue;
        };
        for effect_index in 0..clip.effects.len() {
            for name in scene.clips[clip_index].effects[effect_index].expression_names() {
                let mut resolution = Resolution {
                    visiting: HashSet::new(),
                    cache: &mut cache,
                };
                if let Some(value) = scene.resolve(clip_index, effect_index, &name, &mut resolution)
                {
                    resolved.push(((clip_index, effect_index, name), value));
                }
            }
        }
    }
    for ((clip_index, effect_index, name), value) in resolved {
        if let Some(effect) = clips
            .get_mut(clip_index)
            .and_then(|clip| clip.effects.get_mut(effect_index))
        {
            effect.resolved_expressions.insert(name, value);
        }
    }
}

/// The active clips and layer names one frame's references resolve against.
struct ExpressionScene<'a> {
    remaining: Option<&'a std::cell::Cell<i64>>,
    clips: &'a [CachedClip],
    active: Option<&'a [usize]>,
    current_frame: i32,
    layer_settings: &'a BTreeMap<i32, LayerSetting>,
}

/// The bookkeeping one resolution carries through its reference chain: the keys
/// being resolved right now, which stop a cycle, and the values already computed.
struct Resolution<'a> {
    visiting: HashSet<(usize, usize, String)>,
    cache: &'a mut HashMap<(usize, usize, String), Option<f64>>,
}

impl ExpressionScene<'_> {
    // Native reference scans and substitutions run outside the Lua VM.
    fn charge(&self, work: usize) -> Option<()> {
        if let Some(remaining) = self.remaining {
            let left = remaining.get().saturating_sub(work as i64).max(0);
            remaining.set(left);
            if left == 0 {
                return None;
            }
        }
        Some(())
    }

    fn relative_frame(&self, clip_index: usize) -> i32 {
        self.clips.get(clip_index).map_or(0, |clip| {
            self.current_frame.saturating_sub(clip.start_frame).max(0)
        })
    }

    fn resolve(
        &self,
        clip_index: usize,
        effect_index: usize,
        name: &str,
        resolution: &mut Resolution<'_>,
    ) -> Option<f64> {
        self.charge(64)?;
        // Bound the native call stack independently of the instruction count.
        if resolution.visiting.len() >= 64 {
            if let Some(remaining) = self.remaining {
                remaining.set(0);
            }
            return None;
        }
        let key = (clip_index, effect_index, name.to_owned());
        if let Some(cached) = resolution.cache.get(&key) {
            return *cached;
        }
        if !resolution.visiting.insert(key.clone()) {
            return None;
        }
        let resolved = (|| {
            let effect = self.clips.get(clip_index)?.effects.get(effect_index)?;
            let source = effect.expression_source(name)?;
            self.charge(source.len())?;
            let frame = self.relative_frame(clip_index);
            let substituted = substitute_references(source, &mut |chain| {
                self.resolve_chain(clip_index, effect_index, name, chain, resolution)
            });
            let value = effect.raw_numeric(name, frame).unwrap_or(0.0);
            expression::evaluate_with_budget(
                &substituted,
                effect.time_seconds(frame),
                0,
                value,
                self.remaining,
            )
        })();
        resolution.visiting.remove(&key);
        resolution.cache.insert(key, resolved);
        resolved
    }

    /// Resolves one chain such as `X`, `$`, `ぼかし.範囲`, `above.X` or
    /// `layer1.ぼかし.範囲`.
    fn resolve_chain(
        &self,
        clip_index: usize,
        effect_index: usize,
        self_param: &str,
        chain: &str,
        resolution: &mut Resolution<'_>,
    ) -> Option<f64> {
        self.charge(32)?;
        if chain == "$" {
            return self.resolve_parameter(
                clip_index,
                effect_index,
                self_param,
                self_param,
                resolution,
            );
        }
        let parts = chain.split('.').collect::<Vec<_>>();
        match parts.as_slice() {
            [param] => {
                self.resolve_parameter(clip_index, effect_index, self_param, param, resolution)
            }
            [scope, param] => {
                self.charge(self.layer_settings.len())?;
                if self.is_layer_scope(scope) {
                    let target = self.layer_target(clip_index, scope)?;
                    let target_effect = self.same_effect_on(target, clip_index, effect_index)?;
                    return self.resolve_parameter(
                        target,
                        target_effect,
                        self_param,
                        param,
                        resolution,
                    );
                }
                let target_effect = self.effect_by_name(clip_index, scope)?;
                self.resolve_parameter(clip_index, target_effect, self_param, param, resolution)
            }
            [scope, effect_name, param] => {
                let target = self.layer_target(clip_index, scope)?;
                let target_effect = self.effect_by_name(target, effect_name)?;
                self.resolve_parameter(target, target_effect, self_param, param, resolution)
            }
            _ => None,
        }
    }

    fn resolve_parameter(
        &self,
        clip_index: usize,
        effect_index: usize,
        self_param: &str,
        param: &str,
        resolution: &mut Resolution<'_>,
    ) -> Option<f64> {
        let param = if param == "$" { self_param } else { param };
        let effect = self.clips.get(clip_index)?.effects.get(effect_index)?;
        if effect.expression_source(param).is_some() {
            return self.resolve(clip_index, effect_index, param, resolution);
        }
        effect.raw_numeric(param, self.relative_frame(clip_index))
    }

    fn effect_by_name(&self, clip_index: usize, name: &str) -> Option<usize> {
        self.charge(self.clips.get(clip_index)?.effects.len())?;
        // A reference must resolve to an effect the render loop actually runs;
        // reading a bypassed effect's value would apply a parameter the user
        // turned off.
        self.clips
            .get(clip_index)?
            .effects
            .iter()
            .position(|effect| effect.enabled && (effect.name == name || effect.id == name))
    }

    /// Finds the effect on another layer that corresponds to the referencing
    /// one: same display name when both carry one, otherwise the same id.
    fn same_effect_on(
        &self,
        target_clip: usize,
        source_clip: usize,
        source_effect: usize,
    ) -> Option<usize> {
        self.charge(self.clips.get(target_clip)?.effects.len())?;
        let source = self.clips.get(source_clip)?.effects.get(source_effect)?;
        self.clips
            .get(target_clip)?
            .effects
            .iter()
            // Same rule as `effect_by_name`: a reference resolves to an effect
            // the render loop actually runs, so a bypassed counterpart on the
            // other layer is not a candidate.
            .position(|effect| {
                effect.enabled
                    && ((!source.name.is_empty() && effect.name == source.name)
                        || effect.id == source.id)
            })
    }

    /// Whether a scope token names a layer rather than an effect.
    fn is_layer_scope(&self, scope: &str) -> bool {
        let lower = scope.to_ascii_lowercase();
        lower.starts_with("layer")
            || lower.starts_with("above")
            || lower.starts_with("under")
            || self
                .layer_settings
                .values()
                .any(|setting| !setting.name.is_empty() && setting.name == scope)
    }

    fn layer_target(&self, from_clip: usize, scope: &str) -> Option<usize> {
        self.charge(self.layer_settings.len() + self.clips.len())?;
        let from_layer = self.clips.get(from_clip)?.layer;
        let lower = scope.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("layer")
            && let Ok(layer) = rest.parse::<i32>()
        {
            return self.clip_on_layer(layer);
        }
        if let Some(layer) = self
            .layer_settings
            .iter()
            .find(|(_, setting)| !setting.name.is_empty() && setting.name == scope)
            .map(|(layer, _)| *layer)
        {
            return self.clip_on_layer(layer);
        }
        let (direction, digits) = if let Some(rest) = lower.strip_prefix("above") {
            (1, rest)
        } else {
            (-1, lower.strip_prefix("under")?)
        };
        let count = if digits.is_empty() {
            1
        } else {
            digits.parse::<usize>().ok().filter(|count| *count > 0)?
        };
        self.charge(self.clips.len() * (1 + self.clips.len().max(1).ilog2() as usize))?;
        let layers = self.active_layers();
        let layer = if direction > 0 {
            layers
                .iter()
                .copied()
                .filter(|layer| *layer > from_layer)
                .nth(count - 1)
        } else {
            layers
                .iter()
                .rev()
                .copied()
                .filter(|layer| *layer < from_layer)
                .nth(count - 1)
        }?;
        self.clip_on_layer(layer)
    }

    // The bake already knows the active indices. Timed expressions need to
    // select them at the requested frame only if a layer reference is used.
    fn active_indices(&self) -> impl Iterator<Item = usize> + '_ {
        let len = self.active.map_or(self.clips.len(), <[usize]>::len);
        (0..len).filter_map(|i| {
            if let Some(active) = self.active {
                return Some(active[i]);
            }
            let clip = &self.clips[i];
            (clip.start_frame <= self.current_frame && self.current_frame < clip.end_frame)
                .then_some(i)
        })
    }

    /// Every layer that has an active clip at this frame, sorted ascending.
    fn active_layers(&self) -> Vec<i32> {
        let mut layers = self
            .active_indices()
            .map(|i| self.clips[i].layer)
            .collect::<Vec<_>>();
        layers.sort_unstable();
        layers.dedup();
        layers
    }

    fn clip_on_layer(&self, layer: i32) -> Option<usize> {
        self.active_indices().find(|&index| {
            self.clips
                .get(index)
                .is_some_and(|clip| clip.layer == layer)
        })
    }
}

/// Replaces every resolvable reference chain with its number, leaving unknown
/// chains untouched so the Lua parse fails and the literal value survives.
fn substitute_references(source: &str, resolve: &mut impl FnMut(&str) -> Option<f64>) -> String {
    let mut output = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(character) = rest.chars().next() {
        if character == '@' {
            let after = &rest[1..];
            let name_len = after
                .char_indices()
                .take_while(|(_, character)| character.is_alphanumeric() || *character == '_')
                .map(|(index, character)| index + character.len_utf8())
                .last()
                .unwrap_or(0);
            if name_len > 0 && after[name_len..].starts_with('(') {
                output.push_str(&after[..name_len]);
                rest = &after[name_len..];
                continue;
            }
            output.push(character);
            rest = after;
            continue;
        }
        if is_chain_start(character) {
            let chain_len = rest
                .char_indices()
                .take_while(|(_, character)| is_chain_character(*character))
                .map(|(index, character)| index + character.len_utf8())
                .last()
                .unwrap_or(0);
            let chain = &rest[..chain_len];
            match resolve(chain).and_then(format_resolved) {
                // Wrapped, because a bare negative would rebind: Lua reads
                // `-5^2` as `-(5^2)`, so a reference resolving to -5 used as
                // `X^2` would come out negative.
                Some(number) => {
                    output.push('(');
                    output.push_str(&number);
                    output.push(')');
                }
                None => output.push_str(chain),
            }
            rest = &rest[chain_len..];
            continue;
        }
        output.push(character);
        rest = &rest[character.len_utf8()..];
    }
    output
}

fn is_chain_start(character: char) -> bool {
    character.is_alphabetic() || character == '_' || character == '$'
}

fn is_chain_character(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '$' | '.')
}

fn format_resolved(value: f64) -> Option<String> {
    value.is_finite().then(|| format!("{value}"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct EvaluationKey {
    current_frame: i32,
}

struct BakePlan {
    saving: bool,
    fps: f64,
    scene_width: i32,
    scene_height: i32,
    scene_id: i32,
    clips: Vec<CachedClip>,
    scene_timing: HashMap<i32, (i32, f64)>,
    layer_settings: BTreeMap<i32, LayerSetting>,
    time_buckets: HashMap<i32, Vec<usize>>,
    unindexed_clips: Vec<usize>,
    effect_count: usize,
    timed_scene: std::sync::OnceLock<Arc<TimedScene>>,
    text_measure: Option<Rc<dyn crate::exo::ScriptTextMeasure>>,
}

/// A layer setting reduced to what the frame evaluator needs.
#[derive(Debug, Clone, PartialEq)]
struct LayerSetting {
    /// The user's layer name; references may address a layer by it.
    name: String,
    x: f32,
    y: f32,
    z: f32,
    /// Linear multiplier derived from the stored percentage.
    volume: f32,
}

impl LayerSetting {
    fn from_document(setting: &LayerSettingDocument) -> Self {
        // A non-finite value cannot come from a normalized document, but the
        // evaluator also runs against documents built in tests: an unusable
        // volume falls back to unity instead of muting the layer.
        let volume = if setting.volume_percent.is_finite() {
            (setting.volume_percent / 100.0) as f32
        } else {
            1.0
        };
        Self {
            name: setting.name.trim().to_owned(),
            x: finite_f32(setting.x),
            y: finite_f32(setting.y),
            z: finite_f32(setting.z),
            volume,
        }
    }
}

fn finite_f32(value: f64) -> f32 {
    if value.is_finite() { value as f32 } else { 0.0 }
}

impl BakePlan {
    fn timed_scene(&self) -> Arc<TimedScene> {
        Arc::clone(
            self.timed_scene
                .get_or_init(|| Arc::new(TimedScene::new(self))),
        )
    }

    fn from_document(
        document: &ProjectDocument,
        scene_id: i32,
    ) -> Result<Self, SceneRenderPlanError> {
        let scene = document
            .scenes
            .iter()
            .find(|scene| scene.id == scene_id)
            .ok_or(SceneRenderPlanError::SceneNotFound(scene_id))?;
        let clips = document
            .clips
            .iter()
            .filter(|clip| clip.scene_id == scene_id)
            .map(|clip| CachedClip::from_document(clip, scene.fps))
            .collect();
        let scene_timing = document
            .scenes
            .iter()
            .map(|scene| (scene.id, (scene.duration, scene.fps)))
            .collect();
        let layer_settings = scene
            .layer_settings
            .iter()
            .map(|setting| (setting.layer, LayerSetting::from_document(setting)))
            .collect();
        Ok(Self::from_clips(
            scene.fps,
            scene.width,
            scene.height,
            scene.id,
            clips,
            scene_timing,
            layer_settings,
        ))
    }

    fn from_clips(
        fps: f64,
        scene_width: i32,
        scene_height: i32,
        scene_id: i32,
        clips: Vec<CachedClip>,
        scene_timing: HashMap<i32, (i32, f64)>,
        layer_settings: BTreeMap<i32, LayerSetting>,
    ) -> Self {
        // Bound the index independently of clip duration and project size.
        // Clips that do not fit remain available through a linear fallback.
        const MAX_BUCKET_ENTRIES: usize = 65_536;
        let mut time_buckets: HashMap<i32, Vec<usize>> = HashMap::new();
        let mut unindexed_clips = Vec::new();
        let mut bucket_entries = 0_usize;
        let effect_count = clips.iter().map(|clip| clip.effects.len()).sum();
        for (cached_index, cached) in clips.iter().enumerate() {
            let first_bucket = cached.start_frame / FRAME_BUCKET_SIZE;
            let last_bucket = cached.end_frame.max(cached.start_frame) / FRAME_BUCKET_SIZE;
            let count = (i64::from(last_bucket) - i64::from(first_bucket) + 1) as usize;
            if count > MAX_BUCKET_ENTRIES - bucket_entries {
                unindexed_clips.push(cached_index);
                continue;
            }
            bucket_entries += count;
            for bucket in first_bucket..=last_bucket {
                time_buckets.entry(bucket).or_default().push(cached_index);
            }
        }
        Self {
            saving: false,
            fps,
            scene_width,
            scene_height,
            scene_id,
            clips,
            scene_timing,
            layer_settings,
            time_buckets,
            unindexed_clips,
            effect_count,
            timed_scene: Default::default(),
            text_measure: None,
        }
    }

    fn selected_clips(&self, key: EvaluationKey) -> Vec<usize> {
        let range_start = key.current_frame;
        let range_end = key.current_frame;
        let first_bucket = range_start / FRAME_BUCKET_SIZE;
        let last_bucket = range_end / FRAME_BUCKET_SIZE;
        let mut seen = HashSet::new();
        let mut candidates = self.unindexed_clips.clone();
        for bucket in first_bucket..=last_bucket {
            if let Some(indices) = self.time_buckets.get(&bucket) {
                candidates.extend(indices);
            }
        }
        // Preserve document order even when some clips use the fallback.
        candidates.sort_unstable();
        let mut selected = Vec::new();
        for index in candidates {
            let clip = &self.clips[index];
            if !seen.insert(clip.clip_id) {
                continue;
            }
            // Exclusive end, matching the render loop: a clip that ends on
            // this frame is no longer drawn, so a reference must not read
            // its value instead of the next layer's.
            if clip.start_frame <= range_end && clip.end_frame > range_start {
                selected.push(index);
            }
        }
        selected
    }

    fn compute_frame(&mut self, key: EvaluationKey) -> SceneFramePlan {
        self.compute_output(key, &[])
    }

    fn compute_output(&mut self, key: EvaluationKey, hidden_layers: &[i32]) -> SceneFramePlan {
        let selected = self.selected_clips(key);
        let mut frame_layers = Vec::new();
        let mut frame_audio = Vec::new();
        let mut omitted_animation = Vec::new();
        // One instruction allowance per frame for every animation script in it, so a
        // runaway script cannot eat the bake thread indefinitely.
        let mut script_budget = crate::exo::ScriptDrawBudget::default();
        if let Some(measure) = &self.text_measure {
            script_budget = script_budget.with_text_measure(Rc::clone(measure));
        }

        for &index in &selected {
            let clip = &mut self.clips[index];
            let relative_frame = key.current_frame.saturating_sub(clip.start_frame).max(0);
            for effect in &mut clip.effects {
                effect.prepare_numeric(relative_frame);
            }
            for plugin in &mut clip.audio_plugins {
                plugin.prepare_numeric(relative_frame);
            }
        }
        // References can point at other layers, so they are resolved once every
        // clip has its own values for this frame.
        resolve_scene_expressions(
            &mut self.clips,
            &selected,
            key.current_frame,
            &self.layer_settings,
        );
        let mut group_controls = selected
            .iter()
            .filter_map(|&index| {
                let clip = &self.clips[index];
                (clip.start_frame <= key.current_frame && key.current_frame < clip.end_frame)
                    .then(|| evaluated_group_control(index, clip, key.current_frame))
                    .flatten()
            })
            .collect::<Vec<_>>();
        group_controls.sort_by_key(|control| control.layer);
        let camera = selected
            .iter()
            .filter_map(|&index| {
                let clip = &self.clips[index];
                (clip.start_frame <= key.current_frame && key.current_frame < clip.end_frame)
                    .then(|| evaluated_camera_control(clip, key.current_frame, self.scene_height))
                    .flatten()
                    .map(|camera| (clip.layer, camera))
            })
            .min_by_key(|(layer, _)| *layer)
            .map(|(_, camera)| camera);
        // AviUtl2's layer settings skip objects a camera control has taken over,
        // so the range each active camera covers is computed once per frame.
        let camera_targets = selected
            .iter()
            .filter_map(|&index| {
                let clip = &self.clips[index];
                if !(clip.start_frame <= key.current_frame && key.current_frame < clip.end_frame)
                    || !matches!(clip.clip_type.as_str(), "camera_control" | "camera")
                {
                    return None;
                }
                let relative_frame = key.current_frame.saturating_sub(clip.start_frame).max(0);
                let effect = clip.effects.iter().find(|effect| {
                    effect.enabled && matches!(effect.id.as_str(), "camera_control" | "camera")
                })?;
                let layer_count = effect
                    .float_or("layerCount", 1.0, relative_frame)
                    .round()
                    .max(1.0) as i32;
                Some((clip.layer, layer_count))
            })
            .min_by_key(|(layer, _)| *layer);

        for index in selected {
            let clip = &self.clips[index];
            let relative_frame = key.current_frame.saturating_sub(clip.start_frame).max(0);

            if clip.clip_type == "audio" || clip.clip_type == "video" {
                let mut input = AudioBakeInput {
                    clip_id: clip.clip_id,
                    start_frame: clip.start_frame,
                    duration_frames: clip.duration_frames,
                    has_audio_effect: 0,
                    fps: self.fps,
                    source_start_time: 0.0,
                    speed_percent: DEFAULT_SPEED_PERCENT,
                    direct_time: 0.0,
                    volume: 1.0,
                    master_volume: 1.0,
                    pan: 0.0,
                    fade_in_seconds: 0.0,
                    fade_out_seconds: 0.0,
                    direct_mode: 0,
                    mute: 0,
                    solo: 0,
                    limiter: 0,
                };
                if matches!(self.fps.partial_cmp(&0.0), Some(Ordering::Greater) | None)
                    && let Some(effect) = clip
                        .effects
                        .iter()
                        .find(|effect| effect.enabled && effect.id == "audio")
                {
                    input.has_audio_effect = 1;
                    input.direct_mode = u32::from(matches!(
                        effect
                            .params
                            .get("playMode")
                            .map(payload)
                            .and_then(Value::as_str)
                            .and_then(playback_mode),
                        Some(PlaybackMode::Direct)
                    ));
                    input.source_start_time = effect.float_or("startTime", 0.0, relative_frame);
                    input.speed_percent =
                        effect.float_or("speed", DEFAULT_SPEED_PERCENT, relative_frame);
                    input.direct_time = effect.float_or("directTime", 0.0, relative_frame);
                    input.volume = effect.float_or("volume", 1.0, relative_frame);
                    input.master_volume = effect.float_or("masterVolume", 1.0, relative_frame);
                    input.pan = effect.float_or("pan", 0.0, relative_frame);
                    input.fade_in_seconds = effect.float_or("fadeIn", 0.0, relative_frame);
                    input.fade_out_seconds = effect.float_or("fadeOut", 0.0, relative_frame);
                    input.mute = u32::from(effect.flag_or("mute", false, relative_frame));
                    input.solo = u32::from(effect.flag_or("solo", false, relative_frame));
                    input.limiter = u32::from(effect.flag_or("limiter", true, relative_frame));
                }
                let mut output = bake_audio(input);
                // Scene projection needs a stable entity key even when the legacy single-clip
                // kernel returns its invalid-fps sentinel payload.
                output.clip_id = clip.clip_id;
                if !camera_covers(camera_targets, clip.layer)
                    && let Some(setting) = self.layer_settings.get(&clip.layer)
                {
                    // The layer volume multiplies the object volume; keep the
                    // result non-negative even when a hand-built document has a
                    // value the normalizer would have clamped.
                    output.volume = (output.volume * setting.volume).max(0.0);
                }
                if clip.start_frame <= key.current_frame && key.current_frame < clip.end_frame {
                    frame_audio.push(audio_layer_plan(
                        output,
                        audio_source_path(&clip.clip_type, &clip.effects, relative_frame),
                        evaluated_audio_plugins(&clip.audio_plugins, relative_frame),
                    ));
                }
            }

            if hidden_layers.contains(&clip.layer) {
                continue;
            }
            let mut render_input = RenderBakeInput {
                has_transform: 0,
                x: 0.0,
                y: 0.0,
                z: 0.0,
                rotation_x: 0.0,
                rotation_y: 0.0,
                rotation_z: 0.0,
                scale: 100.0,
                opacity: 1.0,
                aspect: 0.0,
                pivot_x: 0.0,
                pivot_y: 0.0,
                pivot_z: 0.0,
            };
            let mut evaluated_effects = Vec::new();
            let mut active_transform = None;

            for (effect_index, effect) in clip.effects.iter().enumerate() {
                if !effect.enabled || !effect.known {
                    continue;
                }
                if effect.id == "transform" {
                    // A transform that omits a parameter must keep AviUtl's value for
                    // it, not fall to zero: an object saved with only `x` would
                    // otherwise draw at scale 0 - invisible - in the preview and in an
                    // export, while every parameter it does carry looks correct.
                    active_transform = Some((effect_index, effect));
                    render_input.has_transform = 1;
                    render_input.x = effect.float_or("x", 0.0, relative_frame);
                    render_input.y = effect.float_or("y", 0.0, relative_frame);
                    render_input.z = effect.float_or("z", 0.0, relative_frame);
                    render_input.rotation_x = effect.float_or("rotationX", 0.0, relative_frame);
                    render_input.rotation_y = effect.float_or("rotationY", 0.0, relative_frame);
                    render_input.rotation_z = effect.float_or("rotationZ", 0.0, relative_frame);
                    render_input.scale = effect.float_or("scale", 100.0, relative_frame);
                    render_input.opacity = effect.float_or("opacity", 1.0, relative_frame);
                    // A file written by an older build may store the aspect
                    // as a percentage; the compositor multiplies by
                    // `1.0 + aspect`, so an unclamped 100 would stretch the
                    // object 101x wide. Clamping here keeps a stale value from
                    // reaching the compositor at all.
                    render_input.aspect = effect
                        .float_or("aspect", 0.0, relative_frame)
                        .clamp(-1.0, 1.0);
                    render_input.pivot_x = effect.float_or("cx", 0.0, relative_frame);
                    render_input.pivot_y = effect.float_or("cy", 0.0, relative_frame);
                    render_input.pivot_z = effect.float_or("cz", 0.0, relative_frame);
                }
                let mut evaluated_params = BTreeMap::new();
                for name in &effect.all_keys {
                    evaluated_params.insert(name.clone(), effect.value(name, relative_frame));
                }
                evaluated_effects.push(EvaluatedEffect {
                    effect_index,
                    id: effect.id.clone(),
                    params: evaluated_params,
                    group_source: None,
                });
            }
            append_group_control_effects(
                &mut evaluated_effects,
                clip,
                &group_controls,
                &self.clips,
                key.current_frame,
            );
            let render = bake_render(render_input);
            if clip.start_frame <= key.current_frame && key.current_frame < clip.end_frame {
                let mut transform = EvaluatedTransform {
                    x: render.x,
                    y: render.y,
                    z: render.z,
                    rotation_x: render.rotation_x,
                    rotation_y: render.rotation_y,
                    rotation_z: render.rotation_z,
                    scale_percent: render.scale_x * 100.0,
                    opacity: render.opacity,
                    aspect: render_input.aspect,
                    pivot_x: render_input.pivot_x,
                    pivot_y: render_input.pivot_y,
                    pivot_z: render_input.pivot_z,
                };
                let media = media_playback_plan(
                    &clip.clip_type,
                    relative_frame,
                    self.fps,
                    &evaluated_effects,
                );
                let shape = shape_render_plan(&clip.clip_type, &evaluated_effects);
                let text = text_render_plan(
                    &clip.clip_type,
                    relative_frame,
                    clip.duration_frames,
                    self.fps,
                    &evaluated_effects,
                    &TextObjectContext {
                        clip_id: clip.clip_id,
                        layer: clip.layer,
                        start_frame: clip.start_frame,
                        end_frame: clip.end_frame,
                        screen_width: self.scene_width,
                        screen_height: self.scene_height,
                        scene_id: self.scene_id,
                    },
                    &mut transform,
                );
                let runnable = |id: &str| {
                    evaluated_effects.iter().find(|effect| {
                        effect.id == id
                            && effect
                                .params
                                .get("scriptBody")
                                .and_then(Value::as_str)
                                .is_some_and(|body| !body.is_empty())
                    })
                };
                // A group control's filters run once per covered target through
                // `group_source`; running the same animation on the control clip
                // itself would preview nothing and spend its scripts twice.
                let animate = clip.clip_type != "GroupControl"
                    && clip.clip_type != "audio"
                    && runnable("aviutl_anm_script").is_some();
                let custom =
                    runnable("aviutl_script").filter(|_| clip.clip_type == "aviutl_script");
                let stack = std::cell::LazyCell::new(|| clip.script_stack());
                let curves = std::cell::LazyCell::new(|| {
                    Arc::new(script_base_curve(self, index, active_transform))
                });
                // Both script kinds see standard drawing, before animation,
                // group transforms and layer offsets change the composite.
                // `standard` is also the untimed base for `getvalue`; keep the
                // basic-effect contributions below that snapshot so timed and
                // untimed queries describe the same evaluation stage.
                let standard = transform;
                for zoom in evaluated_effects
                    .iter()
                    .filter(|effect| effect.id == "exo_zoom")
                {
                    let base = value_as_f64(zoom.params.get("zoom"), 100.0) / 100.0;
                    let scale_x = base * value_as_f64(zoom.params.get("x"), 100.0) / 100.0;
                    let scale_y = base * value_as_f64(zoom.params.get("y"), 100.0) / 100.0;
                    scale_transform_xy(&mut transform, scale_x as f32, scale_y as f32);
                }
                // ExEdit's basic-effect 回転 adds to the object's rotation rather
                // than replacing its whole transform. Direct filters and filters
                // inherited from a group control are both in `evaluated_effects`.
                for rotation in evaluated_effects
                    .iter()
                    .filter(|effect| effect.id == "exo_rotation")
                {
                    transform.rotation_x +=
                        value_as_f64(rotation.params.get("rotationX"), 0.0) as f32;
                    transform.rotation_y +=
                        value_as_f64(rotation.params.get("rotationY"), 0.0) as f32;
                    transform.rotation_z +=
                        value_as_f64(rotation.params.get("rotationZ"), 0.0) as f32;
                }
                let make_script = |effect: &EvaluatedEffect| {
                    // A filter inherited from a group control keeps that control's
                    // filter stack and its own trackbars. The target still supplies
                    // layer, object id and time: one group animation runs once per
                    // target object, which is what seeded effects such as 点滅 use.
                    let (source_clip_index, source_effect_index) =
                        effect.group_source.unwrap_or((index, effect.effect_index));
                    let source_clip = &self.clips[source_clip_index];
                    let source_frame = key
                        .current_frame
                        .saturating_sub(source_clip.start_frame)
                        .max(0);
                    let script_stack = if source_clip_index == index {
                        Arc::clone(&stack)
                    } else {
                        source_clip.script_stack()
                    };
                    let clock_offset = if self.fps > 0.0 {
                        f64::from(clip.start_frame - source_clip.start_frame) / self.fps
                    } else {
                        0.0
                    };
                    script_render_plan(
                        effect,
                        &ScriptPlanInputs {
                            stack: reindexed_group_stack(
                                script_stack,
                                source_effect_index,
                                effect.effect_index,
                                Arc::clone(&stack.midpoints),
                            ),
                            layers: ScriptLayers {
                                scene: self.timed_scene(),
                                start: clip.start_frame,
                            },
                            track_modes: script_track_modes(
                                &source_clip.effects[source_effect_index],
                                source_frame,
                            ),
                            saving: self.saving,
                            layer: clip.layer,
                            clip_id: clip.clip_id,
                            frame: relative_frame,
                            duration_frames: clip.duration_frames,
                            fps: self.fps,
                            screen: (self.scene_width, self.scene_height),
                            transform: standard,
                            camera: script_camera_at(camera_targets, clip.layer, &camera),
                            filter_object: clip.clip_type == "frame_buffer",
                            base_curve: script_curves(
                                self,
                                source_clip_index,
                                source_effect_index,
                                &curves,
                                clock_offset,
                            ),
                        },
                    )
                };
                let script = custom.map(make_script);
                let mut animation = if animate {
                    // An ExEdit animation script mutates the object's own transform the
                    // same way, before any group control or layer nudge.
                    apply_animation_scripts(
                        &mut evaluated_effects,
                        &mut transform,
                        shape
                            .as_ref()
                            .map(|s| (s.width.round() as u32, s.height.round() as u32)),
                        make_script,
                        &script_budget,
                        clip.clip_id,
                        &mut omitted_animation,
                    )
                } else {
                    None
                };
                // A text script sees and writes the object's own transform, so
                // the group control and layer nudge are applied on top of what
                // the script left rather than being folded into its inputs.
                let group =
                    apply_group_controls(&mut transform, clip.layer, clip.group, &group_controls);
                if let Some(plan) = &mut animation {
                    plan.group = group;
                }
                if !camera_covers(camera_targets, clip.layer)
                    && !is_control_object(&clip.clip_type)
                    && let Some(setting) = self.layer_settings.get(&clip.layer)
                {
                    // Layer offsets are a screen-space nudge added after the
                    // object's own transform and any group control around it.
                    transform.x += setting.x;
                    transform.y += setting.y;
                    transform.z += setting.z;
                }
                let procedural = procedural_object_render_plan(
                    &clip.clip_type,
                    relative_frame,
                    &evaluated_effects,
                );
                let nested_scene = nested_scene_render_plan(
                    &clip.clip_type,
                    relative_frame,
                    &evaluated_effects,
                    self.fps,
                    &self.scene_timing,
                );
                frame_layers.push(RenderLayerPlan {
                    clip_id: clip.clip_id,
                    clip_type: clip.clip_type.clone(),
                    timeline_layer: clip.layer,
                    start_frame: clip.start_frame,
                    duration_frames: clip.duration_frames,
                    relative_frame,
                    clip_by_upper_object: clip.clip_by_upper_object,
                    transform,
                    effects: evaluated_effects,
                    media,
                    shape,
                    text,
                    procedural,
                    nested_scene,
                    script,
                    animation,
                });
            }
        }

        SceneFramePlan {
            frame: key.current_frame,
            layers: frame_layers,
            audio: frame_audio,
            camera,
            omitted_animation,
        }
    }
}

fn value_as_f64(value: Option<&Value>, fallback: f64) -> f64 {
    value
        .map(payload)
        .and_then(|value| {
            numeric_value(value).or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        })
        .filter(|value| value.is_finite())
        .unwrap_or(fallback)
}

fn value_as_bool(value: Option<&Value>, fallback: bool) -> bool {
    value
        .map(payload)
        .and_then(|value| {
            value.as_bool().or_else(|| {
                value
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .map(|value| value != 0.0)
            })
        })
        .unwrap_or(fallback)
}

fn value_as_string(value: Option<&Value>, fallback: &str) -> String {
    value
        .map(payload)
        .and_then(Value::as_str)
        .unwrap_or(fallback)
        .to_owned()
}

fn value_as_color(value: Option<&Value>, fallback: &str) -> RgbaColor {
    let [alpha, red, green, blue] = value
        .map(payload)
        .and_then(Value::as_str)
        .and_then(parse_hex_color)
        .or_else(|| parse_hex_color(fallback))
        .expect("built-in shape colors are valid");
    RgbaColor {
        red,
        green,
        blue,
        alpha,
    }
}

fn shape_render_plan(clip_type: &str, effects: &[EvaluatedEffect]) -> Option<ShapeRenderPlan> {
    let effect = effects.iter().find(|effect| effect.id == clip_type)?;
    let value = |name| effect.params.get(name);
    let (
        kind,
        width_default,
        height_default,
        sides,
        sweep_degrees,
        normalize_vertices,
        even_sides_half_step,
        edge_padding,
    ) = match clip_type {
        "rect" => {
            let kind = match value("shapeType")
                .map(payload)
                .and_then(Value::as_str)
                .unwrap_or("polygon")
            {
                "star" => ShapeKind::Star,
                "pie" => ShapeKind::Pie,
                "arc" => ShapeKind::Arc,
                "donut" => ShapeKind::Donut,
                _ => ShapeKind::Polygon,
            };
            let sides = value_as_f64(value("sides"), 4.0).round().clamp(3.0, 360.0) as u32;
            (kind, 200.0, 200.0, sides, sides as f32, true, true, 2.0)
        }
        "polygon_shape" => (
            ShapeKind::Polygon,
            1_920.0,
            1_080.0,
            value_as_f64(value("sides"), 6.0).round().clamp(3.0, 64.0) as u32,
            360.0,
            false,
            false,
            4.0,
        ),
        "pie_shape" => (
            ShapeKind::Pie,
            1_920.0,
            1_080.0,
            3,
            value_as_f64(value("angle"), 180.0).clamp(1.0, 360.0) as f32,
            false,
            false,
            4.0,
        ),
        _ => return None,
    };
    Some(ShapeRenderPlan {
        kind,
        width: value_as_f64(value("sizeW"), width_default).max(0.0) as f32,
        height: value_as_f64(value("sizeH"), height_default).max(0.0) as f32,
        sides,
        sweep_degrees,
        corner_radius: value_as_f64(value("cornerRadius"), 0.0).max(0.0) as f32,
        inner_radius_percent: value_as_f64(value("innerRadius"), 50.0).clamp(0.0, 100.0) as f32,
        rotation_degrees: value_as_f64(value("rotation"), 0.0) as f32,
        normalize_vertices,
        even_sides_half_step,
        edge_padding,
        fill_color: value_as_color(value("color"), "#66aa99"),
        use_gradient: value_as_bool(value("useGradient"), false),
        gradient_color: value_as_color(value("gradientColor2"), "#ffffff"),
        gradient_kind: if value_as_f64(value("gradientType"), 0.0).round() == 1.0 {
            ShapeGradientKind::Radial
        } else {
            ShapeGradientKind::Linear
        },
        stroke_color: value_as_color(value("strokeColor"), "#ffffff"),
        stroke_width: value_as_f64(value("strokeWidth"), 0.0).max(0.0) as f32,
        dash_length: value_as_f64(value("dashLength"), 0.0).max(0.0) as f32,
        dash_space: value_as_f64(value("dashSpace"), 0.0).max(0.0) as f32,
        opacity: value_as_f64(value("opacity"), 1.0).clamp(0.0, 1.0) as f32,
    })
}

/// The scene and object facts a text script reads through `obj`.
struct TextObjectContext {
    clip_id: i32,
    layer: i32,
    start_frame: i32,
    end_frame: i32,
    screen_width: i32,
    screen_height: i32,
    scene_id: i32,
}

fn text_render_plan(
    clip_type: &str,
    relative_frame: i32,
    duration_frames: i32,
    fps: f64,
    effects: &[EvaluatedEffect],
    context: &TextObjectContext,
    // A text script may write `obj.rz` and friends, which changes this frame's
    // transform; the caller applies it after this returns.
    transform: &mut EvaluatedTransform,
) -> Option<TextRenderPlan> {
    let effect = effects.iter().find(|effect| effect.id == clip_type)?;
    let value = |name| effect.params.get(name);
    if clip_type == "counter" {
        let outline_width = value_as_f64(value("outlineWidth"), 2.0).clamp(0.0, 512.0) as f32;
        let content = counter_text(&effect.params, relative_frame, duration_frames, fps);
        let font_family = value_as_string(value("fontFamily"), "sans-serif");
        let font_size = value_as_f64(value("fontSize"), 64.0).clamp(1.0, 4_096.0) as f32;
        let color = value_as_color(value("color"), "#ffffff");
        let outline_color = value_as_color(value("outlineColor"), "#000000");
        return Some(TextRenderPlan {
            runs_authoritative: true,
            runs: vec![TextRun {
                text: content.clone(),
                color,
                outline_color,
                font_size,
                letter_spacing: 0.0,
                line_spacing: None,
                anchor: crate::text_control::TextAnchor::Flow,
                x_scale: 1.0,
                y_scale: 1.0,
                rotation: 0.0,
                ruby: None,
                emoji: None,
                font_family: None,
                outline_width: None,
                bold: false,
                italic: false,
                strikethrough: false,
            }],
            content,
            font_family,
            font_size,
            bold: false,
            italic: false,
            letter_spacing: 0.0,
            line_spacing: 0.0,
            alignment: TextAlignment::Center,
            color,
            outline_enabled: outline_width > 0.0,
            outline_color,
            outline_width,
            shadow_enabled: false,
            shadow_color: value_as_color(None, "#00000000"),
            shadow_offset_x: 0.0,
            shadow_offset_y: 0.0,
            background_enabled: false,
            background_color: value_as_color(None, "#00000000"),
            background_radius: 0.0,
            background_padding_x: 0.0,
            background_padding_y: 0.0,
            opacity: value_as_f64(value("opacity"), 1.0).clamp(0.0, 1.0) as f32,
        });
    }
    if clip_type != "text" {
        return None;
    }
    let alignment = match value_as_f64(value("alignment"), 4.0).round() as i32 {
        1 => TextAlignment::Left,
        2 => TextAlignment::Right,
        8 => TextAlignment::Justify,
        _ => TextAlignment::Center,
    };
    let raw_content = value_as_string(value("text"), "テキスト");
    // Scripts run before the control-character parse, so their output takes
    // part in timing, colours and the rest of the text pipeline.
    let seconds = relative_frame as f64 / fps.max(0.001);
    let (content, scripted) = crate::expression::expand_text_scripts(
        &raw_content,
        &crate::expression::TextScriptClock {
            time: seconds,
            total_time: duration_frames as f64 / fps.max(0.001),
            frame: relative_frame,
            total_frames: duration_frames,
            frame_rate: fps,
            layer: context.layer,
            start_frame: context.start_frame,
            end_frame: context.end_frame,
            screen_width: context.screen_width,
            screen_height: context.screen_height,
            scene_id: context.scene_id,
            clip_id: context.clip_id,
            transform: crate::expression::TextScriptTransform {
                x: transform.x,
                y: transform.y,
                z: transform.z,
                rotation_x: transform.rotation_x,
                rotation_y: transform.rotation_y,
                rotation_z: transform.rotation_z,
                scale_percent: transform.scale_percent,
                opacity: transform.opacity,
                aspect: transform.aspect,
                pivot_x: transform.pivot_x,
                pivot_y: transform.pivot_y,
                pivot_z: transform.pivot_z,
            },
        },
    );
    // A script that changed the object's transform wins for this frame, the
    // same way `<?obj.rz = obj.time * 360?>` rotates the object in AviUtl.
    if let Some(scripted) = scripted {
        transform.x = scripted.x;
        transform.y = scripted.y;
        transform.z = scripted.z;
        transform.rotation_x = scripted.rotation_x;
        transform.rotation_y = scripted.rotation_y;
        transform.rotation_z = scripted.rotation_z;
        transform.scale_percent = scripted.scale_percent;
        transform.opacity = scripted.opacity;
        transform.aspect = scripted.aspect;
        transform.pivot_x = scripted.pivot_x;
        transform.pivot_y = scripted.pivot_y;
        transform.pivot_z = scripted.pivot_z;
    }
    let font_family = value_as_string(value("fontFamily"), "sans-serif");
    let font_size = value_as_f64(value("fontSize"), 48.0).clamp(1.0, 4_096.0) as f32;
    let letter_spacing = value_as_f64(value("letterSpacing"), 0.0) as f32;
    let color = value_as_color(value("color"), "#ffffff");
    let outline_color = value_as_color(value("outlineColor"), "#000000");
    let speed = value_as_f64(value("speed"), 0.0).clamp(0.0, 1_000.0) as f32;
    let time = seconds as f32;
    let line_spacing = value_as_f64(value("lineSpacing"), 0.0).max(0.0) as f32;
    let bold = value_as_bool(value("fontBold"), false);
    let italic = value_as_bool(value("fontItalic"), false);
    let runs = crate::text_control::parse_text_runs_at(
        &content,
        TextBaseStyle {
            color,
            outline_color,
            font_size,
            letter_spacing,
            line_spacing: (line_spacing > 0.0).then_some(line_spacing),
            anchor: crate::text_control::TextAnchor::Flow,
            x_scale: 1.0,
            y_scale: 1.0,
            rotation: 0.0,
            ruby: None,
            emoji: None,
            font_family: None,
            // The object's own outline width is the fallback a bare `<s>`
            // restores; a run without `<s...,outline>` keeps it.
            outline_width: None,
            bold,
            italic,
        },
        speed,
        time,
    );
    Some(TextRenderPlan {
        runs_authoritative: true,
        runs,
        content,
        font_family,
        font_size,
        bold,
        italic,
        letter_spacing,
        line_spacing,
        alignment,
        color,
        outline_enabled: value_as_bool(value("outlineEnabled"), false),
        outline_color,
        outline_width: value_as_f64(value("outlineWidth"), 2.0).clamp(0.0, 512.0) as f32,
        shadow_enabled: value_as_bool(value("shadowEnabled"), false),
        shadow_color: value_as_color(value("shadowColor"), "#80000000"),
        shadow_offset_x: value_as_f64(value("shadowOffsetX"), 5.0) as f32,
        shadow_offset_y: value_as_f64(value("shadowOffsetY"), 5.0) as f32,
        background_enabled: value_as_bool(value("bgEnabled"), false),
        background_color: value_as_color(value("backgroundColor"), "#80000000"),
        background_radius: value_as_f64(value("backgroundRadius"), 10.0).max(0.0) as f32,
        background_padding_x: value_as_f64(value("backgroundPaddingX"), 20.0).max(0.0) as f32,
        background_padding_y: value_as_f64(value("backgroundPaddingY"), 10.0).max(0.0) as f32,
        opacity: 1.0,
    })
}

fn counter_text(
    params: &BTreeMap<String, Value>,
    relative_frame: i32,
    duration_frames: i32,
    fps: f64,
) -> String {
    let value = |name| params.get(name);
    let mode = value_as_string(value("mode"), "frame");
    let counter_value = match mode.as_str() {
        "time" => f64::from(relative_frame) / fps.max(0.001),
        "value" => {
            let progress = if duration_frames > 0 {
                (f64::from(relative_frame) / f64::from(duration_frames)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let start = value_as_f64(value("startValue"), 0.0);
            let end = value_as_f64(value("endValue"), 100.0);
            start + (end - start) * progress
        }
        _ => f64::from(relative_frame),
    };
    let decimals = value_as_f64(value("decimals"), 0.0)
        .round()
        .clamp(0.0, 100.0) as usize;
    let digits = value_as_f64(value("digits"), 0.0)
        .round()
        .clamp(0.0, 4_096.0) as usize;
    let mut number = format!("{counter_value:.decimals$}");
    let negative = number.starts_with('-');
    let body = number.strip_prefix('-').unwrap_or(&number);
    let (integer, fraction) = body.split_once('.').unwrap_or((body, ""));
    if digits > integer.len() {
        let mut padded = String::with_capacity(number.len() + digits - integer.len());
        if negative {
            padded.push('-');
        }
        padded.extend(std::iter::repeat_n('0', digits - integer.len()));
        padded.push_str(integer);
        if decimals > 0 {
            padded.push('.');
            padded.push_str(fraction);
        }
        number = padded;
    }
    format!(
        "{}{}{}",
        value_as_string(value("prefix"), ""),
        number,
        value_as_string(value("suffix"), "")
    )
}

/// Read-only expression inputs shared by all timed queries in a bake plan.
/// The normal frame cache must never supply numbers from the playhead to a
/// different sample. Keep only numeric inputs, references and shared tracks,
/// not media, script bodies, audio plugins or per-frame caches.
#[derive(Debug, PartialEq)]
struct TimedScene {
    clips: Vec<CachedClip>,
    layer_settings: BTreeMap<i32, LayerSetting>,
    visual_layers: BTreeMap<i32, Vec<usize>>,
    fingerprint: u64,
}

impl TimedScene {
    fn new(plan: &BakePlan) -> Self {
        let clips: Vec<_> = plan
            .clips
            .iter()
            .map(|clip| CachedClip {
                clip_id: clip.clip_id,
                clip_type: clip.clip_type.clone(),
                layer: clip.layer,
                start_frame: clip.start_frame,
                duration_frames: clip.duration_frames,
                end_frame: clip.end_frame,
                effects: clip
                    .effects
                    .iter()
                    .map(|effect| CachedEffect {
                        id: effect.id.clone(),
                        name: effect.name.clone(),
                        enabled: effect.enabled,
                        known: effect.known,
                        fps: effect.fps,
                        params: effect
                            .params
                            .iter()
                            .filter(|(_, value)| {
                                qt_number(value).is_some()
                                    || value.as_str().is_some_and(expression::is_expression)
                            })
                            .map(|(name, value)| (name.clone(), value.clone()))
                            .collect(),
                        tracks: effect.tracks.clone(),
                        expressions: effect.expressions.clone(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })
            .collect();
        // A deferred script may construct a layer name dynamically. Hash
        // numeric scene inputs once per plan, not once per script or frame.
        let mut hash = DefaultHasher::new();
        let mut visual_layers = BTreeMap::<i32, Vec<usize>>::new();
        for (index, clip) in clips.iter().enumerate() {
            if clip.clip_type != "audio" && !is_control_object(&clip.clip_type) {
                visual_layers.entry(clip.layer).or_default().push(index);
            }
            (
                clip.clip_id,
                &clip.clip_type,
                clip.layer,
                clip.start_frame,
                clip.end_frame,
            )
                .hash(&mut hash);
            for effect in &clip.effects {
                (
                    &effect.id,
                    &effect.name,
                    effect.enabled,
                    effect.known,
                    &effect.params,
                    &effect.expressions,
                )
                    .hash(&mut hash);
                for (name, track) in &effect.tracks {
                    (name, &track.points, &track.fallback).hash(&mut hash);
                }
            }
        }
        for (layer, settings) in &plan.layer_settings {
            (layer, &settings.name).hash(&mut hash);
        }
        Self {
            fingerprint: hash.finish(),
            visual_layers,
            clips,
            layer_settings: plan.layer_settings.clone(),
        }
    }
}

/// A layer query starts on the caller's clock, then locates the visual
/// clip at that absolute frame. Never run scripts on the referenced layer.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ScriptLayers {
    scene: Arc<TimedScene>,
    start: i32,
}

impl Hash for ScriptLayers {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.scene.fingerprint, self.start).hash(state);
    }
}

impl ScriptLayers {
    pub(crate) fn sample(
        &self,
        layer: i32,
        key: &str,
        offset: i32,
        seconds: f64,
        remaining: &std::cell::Cell<i64>,
    ) -> Option<f64> {
        let current_frame = self.start.checked_add(offset)?;
        let scene = ExpressionScene {
            remaining: Some(remaining),
            clips: &self.scene.clips,
            active: None,
            current_frame,
            layer_settings: &self.scene.layer_settings,
        };
        let candidates = self.scene.visual_layers.get(&(layer - 1))?;
        scene.charge(candidates.len())?;
        let index = candidates.iter().copied().find(|&index| {
            let clip = &scene.clips[index];
            clip.start_frame <= current_frame && current_frame < clip.end_frame
        })?;
        // The classic time branch checks that a target exists, but still
        // subtracts the querying object's start rather than the target's.
        if key == "time" {
            return Some(seconds);
        }
        let clip = &scene.clips[index];
        scene.charge(clip.effects.len())?;
        let effect_index = clip
            .effects
            .iter()
            .rposition(|e| e.enabled && e.known && e.id == "transform");
        let (name, default) = match key {
            "zoom" => ("scale", 100.0),
            "alpha" => ("opacity", 1.0),
            "rx" => ("rotationX", 0.0),
            "ry" => ("rotationY", 0.0),
            "rz" => ("rotationZ", 0.0),
            "x" | "y" | "z" | "cx" | "cy" | "cz" | "aspect" => (key, 0.0),
            _ => return None,
        };
        let Some(effect_index) = effect_index else {
            return Some(default);
        };
        let effect = &clip.effects[effect_index];
        if !effect.params.contains_key(name) && !effect.tracks.contains_key(name) {
            return Some(default);
        }
        let frame = scene.relative_frame(index);
        let value = if effect.expression_source(name).is_some() {
            TimedExpression {
                scene: self.scene.clone(),
                clip: index,
                effect: effect_index,
                name: name.to_owned(),
            }
            .sample(frame, remaining)
        } else {
            qt_double(Some(&effect.raw_value(name, frame)))
        };
        let limit = if name == "aspect" {
            1.0
        } else {
            MAX_EVALUATED_VALUE
        };
        Some(value.clamp(-limit, limit))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TimedExpression {
    scene: Arc<TimedScene>,
    clip: usize,
    effect: usize,
    name: String,
}

impl TimedExpression {
    pub(crate) fn last_frame(&self) -> i32 {
        self.scene.clips[self.clip]
            .duration_frames
            .saturating_sub(1)
            .max(0)
    }

    pub(crate) fn source(&self) -> Option<&str> {
        self.scene.clips[self.clip].effects[self.effect].expression_source(&self.name)
    }

    pub(crate) fn sample(&self, frame: i32, remaining: &std::cell::Cell<i64>) -> f64 {
        let clip = &self.scene.clips[self.clip];
        let current_frame = clip.start_frame.saturating_add(frame);
        let scene = ExpressionScene {
            remaining: Some(remaining),
            clips: &self.scene.clips,
            active: None,
            current_frame,
            layer_settings: &self.scene.layer_settings,
        };
        let effect = &clip.effects[self.effect];
        let mut resolution = Resolution {
            visiting: HashSet::new(),
            cache: &mut HashMap::new(),
        };
        let value = scene
            .resolve(self.clip, self.effect, &self.name, &mut resolution)
            .map(Value::from)
            // Do not restart a failed inline expression with a fresh allowance.
            .unwrap_or_else(|| effect.raw_value(&self.name, frame));
        qt_double(Some(&value))
    }
}

/// Only build curves for transform fields that timed getvalue can address.
fn script_base_curve(
    plan: &BakePlan,
    clip: usize,
    transform: Option<(usize, &CachedEffect)>,
) -> BTreeMap<String, crate::exo::ScriptCurve> {
    let mut curves = BTreeMap::new();
    let Some((effect, transform)) = transform else {
        return curves;
    };
    for (key, name) in [
        ("x", "x"),
        ("y", "y"),
        ("z", "z"),
        ("rotationX", "rx"),
        ("rotationY", "ry"),
        ("rotationZ", "rz"),
        ("scale", "zoom"),
        ("opacity", "alpha"),
        ("aspect", "aspect"),
        ("cx", "cx"),
        ("cy", "cy"),
        ("cz", "cz"),
    ] {
        if let Some(curve) = script_curve(plan, clip, effect, transform, key) {
            curves.insert(name.to_owned(), curve);
        }
    }
    curves
}

fn script_curve(
    plan: &BakePlan,
    clip: usize,
    effect: usize,
    source: &CachedEffect,
    key: &str,
) -> Option<crate::exo::ScriptCurve> {
    let expression = source.expression_source(key).map(|_| TimedExpression {
        scene: plan.timed_scene(),
        clip,
        effect,
        name: key.to_owned(),
    });
    let points = match source.tracks.get(key) {
        Some(track) if track.numeric && !track.points.is_empty() => Arc::clone(&track.points),
        _ if expression.is_some() => Arc::default(),
        _ => return None,
    };
    Some(crate::exo::ScriptCurve {
        fps: source.fps,
        points,
        expression,
        time_offset: 0.0,
    })
}

/// Share the transform curves, but bind each animation's own trackbars.
/// The deferred object plan keeps the same curves for pixel retries.
fn script_curves(
    plan: &BakePlan,
    clip: usize,
    effect: usize,
    base: &Arc<BTreeMap<String, crate::exo::ScriptCurve>>,
    time_offset: f64,
) -> Arc<BTreeMap<String, crate::exo::ScriptCurve>> {
    let source = &plan.clips[clip].effects[effect];
    let mut curves = Arc::clone(base);
    for key in source
        .all_keys
        .iter()
        .filter(|key| key.starts_with("track"))
    {
        if let Some(mut curve) = script_curve(plan, clip, effect, source, key) {
            curve.time_offset = time_offset;
            Arc::make_mut(&mut curves).insert(format!("track.{key}"), curve);
        }
    }
    curves
}

/// Prefer the retained motion number. A sampled script and a native linear
/// track can have identical keyframes but different modes in ExEdit.
fn script_track_modes(effect: &CachedEffect, frame: i32) -> [u8; 4] {
    use crate::keyframe_document::point_frame;
    let mode = |motion: &str| {
        motion
            .split('@')
            .next()?
            .trim()
            .parse::<i32>()
            .ok()
            .map(|id| (id & 15) as u8)
    };
    ["track0", "track1", "track2", "track3"].map(|name| {
        let raw = effect
            .params
            .get("exoTracks")
            .and_then(|tracks| tracks.get(name))
            .and_then(Value::as_str)
            .and_then(crate::exo::TrackValue::parse);
        let original = raw
            .as_ref()
            .and_then(|track| track.motion.as_deref())
            .and_then(mode);
        let Some(track) = effect
            .tracks
            .get(name)
            .filter(|track| track.points.len() >= 2)
        else {
            // Equal endpoints can be folded to a constant at import time.
            // A deleted animated track must not resurrect its old mode.
            return if raw
                .as_ref()
                .is_some_and(|track| track.end == Some(track.start))
            {
                original.unwrap_or(0)
            } else {
                0
            };
        };
        let points = &track.points;
        if let Some(saved) = points
            .last()
            .and_then(|point| point.get("options"))
            .and_then(|opts| opts.get("exoMotion"))
            .and_then(Value::as_str)
            .and_then(mode)
        {
            return saved;
        }
        let index = points
            .partition_point(|p| point_frame(p) <= frame)
            .saturating_sub(1)
            .min(points.len() - 2);
        match points[index]
            .get("interp")
            .and_then(Value::as_str)
            .unwrap_or("linear")
        {
            "linear" => 1,
            "none" => 3,
            "random" => 6,
            "alternate" => 8,
            name if name.starts_with("ease_") => 7,
            _ => 2,
        }
    })
}

type ScriptTrackValues = (Vec<(String, f64)>, Vec<(String, bool)>);

/// A script effect's track and check values at this frame: the flat, typed
/// parameters first — these are what the settings editor writes and what a keyframed
/// script parameter evaluates through — then any raw `exoTracks`/`exoChecks` entry the
/// flat form has not replaced.
fn script_values_at_frame(effect: &EvaluatedEffect) -> ScriptTrackValues {
    let mut tracks = Vec::new();
    let mut checks = Vec::new();
    for (name, value) in &effect.params {
        if name == "exoTracks" || name == "exoChecks" {
            continue;
        }
        if let Some(number) = value.as_f64()
            && name.starts_with("track")
        {
            tracks.push((name.clone(), number));
        } else if name.starts_with("check")
            && let Some(number) = numeric_value(value)
        {
            // prepare_numeric turns keyframed booleans into 0/1. A zero still
            // overrides the original exoChecks entry.
            checks.push((name.clone(), number != 0.0));
        }
    }
    let nested = effect.params.get("exoTracks");
    let nested_checks = effect.params.get("exoChecks");
    for (name, number) in script_track_values(nested) {
        if !tracks.iter().any(|(key, _)| key == &name) {
            tracks.push((name, number));
        }
    }
    for (name, flag) in script_check_values(nested_checks) {
        if !checks.iter().any(|(key, _)| key == &name) {
            checks.push((name, flag));
        }
    }
    (tracks, checks)
}

/// Only a direct filter call with literal arguments can stay on the GPU after
/// an earlier Lua entry suspended. A computed argument (even `x or 0`) can
/// depend on a global that doesn't exist until the worker has decoded the image.
fn independent_filter(script: &ScriptRenderPlan) -> bool {
    use luna_core::frontend::ast::{Expr, Stat};
    if script.dialog.as_ref().is_some_and(|s| !s.is_empty()) || script.body.len() > 4096 {
        return false;
    }
    let Ok(chunk) = luna_core::frontend::parse(
        script.body.as_bytes(),
        luna_core::version::LuaVersion::Lua51,
    ) else {
        return false;
    };
    chunk.block.stats.iter().all(|&id| {
        let Stat::Call(call) = chunk.stat(id) else {
            return false;
        };
        let Expr::Call { func, args, .. } = chunk.expr(*call) else {
            return false;
        };
        let effect = match chunk.expr(*func) {
            Expr::Name(n) => n.text.as_ref() == "effect",
            Expr::Index { obj, key } => {
                matches!(chunk.expr(*obj), Expr::Name(n) if n.text.as_ref() == "obj")
                    && matches!(chunk.expr(*key), Expr::Str(k) if k == b"effect")
            }
            _ => false,
        };
        effect
            && args.iter().all(|&id| {
                matches!(
                    chunk.expr(id),
                    Expr::Int(_)
                        | Expr::Float(_)
                        | Expr::Str(_)
                        | Expr::True
                        | Expr::False
                        | Expr::Nil
                )
            })
    })
}

/// Runs every `aviutl_anm_script` effect in stack order and folds what each one
/// mutated into the layer transform: `ox…rz` add, `zoom` and `alpha` multiply, in the
/// units ExEdit's `obj` fields document.
///
/// The obj table an animation script sees starts at ExEdit's animation state — offsets
/// zero, zoom and alpha at one — and `obj.getvalue` reads the standard drawing
/// before the chain. Insert visual passes at the script's own stack position.
/// A failed evaluation must leave neither a partial transform nor filters.
/// Applies an ExEdit 拡大率 filter's independent X/Y factors on top of the
/// transform's existing uniform scale and aspect. Freya's transform stores one
/// uniform scale plus a signed aspect, so re-encode the resulting axis scales.
fn scale_transform_xy(transform: &mut EvaluatedTransform, x_factor: f32, y_factor: f32) {
    let scale = transform.scale_percent / 100.0;
    let aspect = transform.aspect;
    let current_x = scale * if aspect >= 0.0 { 1.0 + aspect } else { 1.0 };
    let current_y = scale * if aspect < 0.0 { 1.0 - aspect } else { 1.0 };
    let x = current_x * x_factor.max(0.0);
    let y = current_y * y_factor.max(0.0);
    if x >= y {
        transform.scale_percent = y * 100.0;
        transform.aspect = if y > 0.0 { x / y - 1.0 } else { 0.0 };
    } else {
        transform.scale_percent = x * 100.0;
        transform.aspect = if x > 0.0 { 1.0 - y / x } else { 0.0 };
    }
}

fn apply_animation_scripts(
    effects: &mut Vec<EvaluatedEffect>,
    transform: &mut EvaluatedTransform,
    object_size: Option<(u32, u32)>,
    make_script: impl Fn(&EvaluatedEffect) -> ScriptRenderPlan,
    budget: &crate::exo::ScriptDrawBudget,
    clip_id: i32,
    omitted_animation: &mut Vec<String>,
) -> Option<Box<AnimationRasterPlan>> {
    use crate::exo::ScriptDrawError as DrawError;
    let mut batch = crate::exo::ScriptAnimationBatch::default();
    let mut scripts = Vec::new();
    let mut prefix = 0;
    let mut state_prefix = Vec::new();
    let mut reset_state = false;
    let mut suspended = false;
    let mut object_size = object_size;
    let original = std::mem::take(effects);
    effects.reserve(original.len());
    for effect in original {
        effects.push(effect);
        let effect = effects.last().unwrap();
        if effect.id != "aviutl_anm_script" {
            continue;
        }
        if !effect
            .params
            .get("scriptBody")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            continue;
        }
        let script = make_script(effect);
        let effect_index = effect.effect_index;
        let input_size = object_size;
        let defer = suspended
            && script.body.len() <= crate::exo::MAX_SCRIPT_BODY_BYTES
            && !independent_filter(&script);
        let result =
            (!defer).then(|| script.evaluate_animation_entry(&mut batch, budget, input_size));
        let replay = match result {
            None
            | Some(Err(
                DrawError::NeedsPixels { .. } | DrawError::NeedsAudio | DrawError::NeedsMedia,
            )) => {
                // Lua aborted mid-entry: its globals may be partial, so later
                // planning must wait for the worker's ordered replay.
                suspended = true;
                object_size = None;
                false
            }
            Some(Err(DrawError::Budget)) => {
                let message = format!(
                    "clip #{clip_id} animation exceeded the shared frame script allowance; later animations were omitted"
                );
                if !omitted_animation
                    .iter()
                    .any(|existing| existing == &message)
                {
                    omitted_animation.push(message);
                }
                state_prefix.clear();
                reset_state = true;
                suspended = false;
                continue;
            }
            Some(Err(DrawError::InvalidInput)) => {
                let message = format!(
                    "clip #{clip_id} animation script input was invalid or oversized; the animation was omitted"
                );
                if !omitted_animation
                    .iter()
                    .any(|existing| existing == &message)
                {
                    omitted_animation.push(message);
                }
                state_prefix.clear();
                reset_state = true;
                suspended = false;
                continue;
            }
            Some(Err(error)) => {
                let message = format!("clip #{clip_id} animation script failed: {error}");
                if !omitted_animation
                    .iter()
                    .any(|existing| existing == &message)
                {
                    omitted_animation.push(message);
                }
                state_prefix.push(AnimationStateStep {
                    script,
                    size: input_size,
                    failed: true,
                });
                continue;
            }
            Some(Ok(output)) if !output.draws.is_empty() || !output.buffer_ops.is_empty() => {
                object_size = None;
                let passes = animation_draw_passes(effect_index, &output);
                let replay = passes.is_some();
                if let Some(passes) = passes {
                    effects.extend(passes);
                }
                replay
            }
            Some(Ok(output)) => {
                let before = effects.len();
                if let Some(next) = transform.checked_script_animation(&output) {
                    *transform = next;
                    for call in output.effects {
                        if let crate::exo::ScriptEffectCall::LayerFilter(filter) = call {
                            object_size = object_size.map(|(w, h)| filter.dimensions(w, h));
                            effects.push(animation_filter(effect_index, filter));
                        }
                    }
                } else {
                    let message = format!(
                        "clip #{clip_id} animation produced a non-finite transform; the animation was omitted"
                    );
                    if !omitted_animation
                        .iter()
                        .any(|existing| existing == &message)
                    {
                        omitted_animation.push(message);
                    }
                }
                if effects.len() == before {
                    state_prefix.push(AnimationStateStep {
                        script,
                        size: input_size,
                        failed: false,
                    });
                    continue;
                }
                true
            }
        };
        scripts.push(AnimationStep {
            script,
            replay,
            state_prefix: std::mem::take(&mut state_prefix),
            reset_state: std::mem::take(&mut reset_state),
        });
        if !replay {
            prefix = scripts.len();
        }
    }
    scripts.truncate(prefix);
    (prefix != 0).then(|| {
        Box::new(AnimationRasterPlan {
            scripts,
            group: identity_matrix(),
        })
    })
}

/// A draw copies the current filtered object onto a separate canvas. Later
/// filters keep reading the object, never the blended result. Validate the
/// whole sequence before publishing any pass; CPU resources and transformed
/// quads require a different draw path.
fn animation_draw_passes(
    effect_index: usize,
    output: &crate::exo::ScriptDrawOutput,
) -> Option<Vec<EvaluatedEffect>> {
    use crate::exo::{ScriptBlend, ScriptDrawTarget, ScriptEffectCall, ScriptTransform};
    if !output.buffer_ops.is_empty() || output.draws.len() > 32 {
        return None;
    }
    let mut passes = Vec::new();
    let mut cursor = 0;
    for (index, draw) in output.draws.iter().enumerate() {
        let alpha = draw.transform.alpha;
        if draw.resource.is_some()
            || draw.quad.is_some()
            || draw.target != ScriptDrawTarget::Frame
            || !alpha.is_finite()
            || draw.transform
                != (ScriptTransform {
                    alpha,
                    ..Default::default()
                })
        {
            return None;
        }
        for call in output.effects.get(cursor..draw.after_effect)? {
            let ScriptEffectCall::LayerFilter(filter) = call else {
                return None;
            };
            passes.push(animation_filter(effect_index, *filter));
        }
        cursor = draw.after_effect;
        let blend = match draw.blend {
            ScriptBlend::Normal => 0,
            ScriptBlend::Add => 1,
            ScriptBlend::Subtract => 2,
            ScriptBlend::Multiply => 3,
            ScriptBlend::Screen => 4,
            ScriptBlend::Overlay => 5,
            ScriptBlend::Lighten => 6,
            ScriptBlend::Darken => 7,
            ScriptBlend::Luma => 8,
            ScriptBlend::ColorDifference => 9,
            ScriptBlend::AlphaAdd
            | ScriptBlend::AlphaMax
            | ScriptBlend::AlphaSub
            | ScriptBlend::AlphaAdd2 => return None,
        };
        passes.push(EvaluatedEffect {
            effect_index,
            id: "aviutl_draw".into(),
            params: BTreeMap::from([
                ("blend".into(), Value::from(blend)),
                ("alpha".into(), Value::from(alpha.clamp(0.0, 1.0))),
                ("first".into(), Value::from(index == 0)),
                ("last".into(), Value::from(index + 1 == output.draws.len())),
            ]),
            group_source: None,
        });
    }
    Some(passes)
}

fn animation_filter(effect_index: usize, filter: crate::exo::ScriptFilter) -> EvaluatedEffect {
    use crate::exo::ScriptFilter;
    // An animation pass runs before the object exists, so a filter that needs its
    // pixels cannot be part of one.
    if filter.needs_object_pixels() {
        unreachable!("object-space filters run on the decoded object");
    }
    let (id, params) = match filter {
        ScriptFilter::RgbSplit(split) => {
            let [x, y] = split.displacement();
            (
                "aviutl_rgb_split",
                BTreeMap::from([
                    ("dx".into(), Value::from(x)),
                    ("dy".into(), Value::from(y)),
                    ("strength".into(), Value::from(split.strength)),
                    ("mode".into(), Value::from(split.mode)),
                ]),
            )
        }
        ScriptFilter::DirectionalBlur {
            radius,
            angle,
            fixed,
        } => (
            "aviutl_directional_blur",
            BTreeMap::from([
                ("radius".into(), Value::from(radius)),
                ("angle".into(), Value::from(angle)),
                ("fixed".into(), Value::from(fixed)),
            ]),
        ),
        ScriptFilter::LumaKey {
            threshold,
            feather,
            mode,
        } => (
            "aviutl_luma_key",
            BTreeMap::from([
                ("threshold".into(), Value::from(threshold)),
                ("feather".into(), Value::from(feather)),
                ("mode".into(), Value::from(mode)),
            ]),
        ),
        ScriptFilter::ColorCorrection(correction) => (
            "aviutl_color_correction",
            BTreeMap::from([(
                "coefficients".into(),
                serde_json::json!(correction.coefficients()),
            )]),
        ),
        ScriptFilter::Gradient(gradient) => (
            "aviutl_gradient",
            BTreeMap::from([("gradient".into(), serde_json::json!(gradient))]),
        ),
        ScriptFilter::Blur {
            radius,
            aspect,
            glow,
            fixed,
        } => {
            let (x, y) = ScriptFilter::blur_radii(radius, aspect);
            (
                "aviutl_blur",
                BTreeMap::from([
                    ("radiusX".into(), Value::from(x)),
                    ("radiusY".into(), Value::from(y)),
                    ("glow".into(), Value::from(glow)),
                    ("fixed".into(), Value::from(fixed)),
                ]),
            )
        }
        ScriptFilter::Mosaic { size, tile } => (
            "aviutl_mosaic",
            BTreeMap::from([
                ("size".into(), Value::from(size)),
                ("tile".into(), Value::from(tile)),
            ]),
        ),
        ScriptFilter::Monochrome {
            color,
            strength,
            preserve_luma,
        } => (
            "monochrome",
            BTreeMap::from([
                ("color".into(), Value::from(format!("#{color:06x}"))),
                ("strength".into(), Value::from(strength * 100.0)),
                ("preserveLuma".into(), Value::from(preserve_luma)),
            ]),
        ),
        ScriptFilter::Invert {
            flip_x,
            flip_y,
            luma,
            chroma,
            alpha,
        } => (
            "aviutl_invert",
            BTreeMap::from([
                ("flipX".into(), Value::from(flip_x)),
                ("flipY".into(), Value::from(flip_y)),
                ("luma".into(), Value::from(luma)),
                ("chroma".into(), Value::from(chroma)),
                ("alpha".into(), Value::from(alpha)),
            ]),
        ),
        ScriptFilter::DiagonalClip {
            center,
            angle,
            width,
            blur,
        } => (
            "aviutl_diagonal_clip",
            BTreeMap::from([
                ("centerX".into(), Value::from(center[0])),
                ("centerY".into(), Value::from(center[1])),
                ("angle".into(), Value::from(angle)),
                ("width".into(), Value::from(width)),
                ("blur".into(), Value::from(blur)),
            ]),
        ),
        // The guard above rejects every object-space filter, so nothing should reach
        // this arm; a new animation-capable filter needs its own arm instead.
        _ => unreachable!("object-space filters run on the decoded object"),
    };
    EvaluatedEffect {
        effect_index,
        id: id.into(),
        params,
        group_source: None,
    }
}

impl EvaluatedTransform {
    /// Apply the supported animation fields as one change. A script that draws
    /// replaces the object's picture rather than moving it; neither that case nor
    /// an invalid numeric result may leave a partial transform behind.
    pub fn with_script_animation(self, output: &crate::exo::ScriptDrawOutput) -> Self {
        self.checked_script_animation(output).unwrap_or(self)
    }

    pub fn checked_script_animation(self, output: &crate::exo::ScriptDrawOutput) -> Option<Self> {
        let m = output.transform;
        // Entrance scripts derive aspect from the two axes. At zero scale the
        // ratio can be 0/0, but it cannot change the collapsed picture.
        let valid_aspect = m.aspect.is_finite() || (m.zoom == 0.0 && m.aspect.is_nan());
        if !output.draws.is_empty()
            || !output.buffer_ops.is_empty()
            || !valid_aspect
            || ![m.cx, m.cy, m.cz].into_iter().all(f64::is_finite)
        {
            return None;
        }
        let mut next = self;
        next.x += m.ox as f32;
        next.y += m.oy as f32;
        next.z += m.oz as f32;
        next.rotation_x += m.rx as f32;
        next.rotation_y += m.ry as f32;
        next.rotation_z += m.rz as f32;
        next.scale_percent *= m.zoom as f32;
        next.opacity *= (m.alpha as f32).clamp(0.0, 1.0);
        if [
            next.x,
            next.y,
            next.z,
            next.rotation_x,
            next.rotation_y,
            next.rotation_z,
            next.scale_percent,
            next.opacity,
            m.alpha as f32,
        ]
        .into_iter()
        .all(f32::is_finite)
        {
            next.scale_percent = next.scale_percent.clamp(0.0, 1.0e6);
            next.opacity = next.opacity.clamp(0.0, 1.0);
            Some(next)
        } else {
            None
        }
    }
}

/// Timing and scene facts a script plan needs, bundled to keep the extractor's
/// signature small.
#[derive(Debug, Clone)]
struct ScriptPlanInputs {
    layers: ScriptLayers,
    track_modes: [u8; 4],
    stack: Arc<crate::exo::ScriptStack>,
    saving: bool,
    layer: i32,
    clip_id: i32,
    frame: i32,
    duration_frames: i32,
    fps: f64,
    screen: (i32, i32),
    transform: EvaluatedTransform,
    camera: Option<crate::exo::ScriptCamera>,
    /// Keyframed transform curves for `obj.getvalue`'s time form.
    base_curve: Arc<BTreeMap<String, crate::exo::ScriptCurve>>,
    /// The clip is a frame-buffer filter object.
    filter_object: bool,
}

/// A group control's script keeps its source filter stack, but its `effect_index`
/// is the merge position in the target's layer effect list (which is what the
/// preview uses to place script-generated passes). Copy the source stack positions
/// to that index so neighbour queries still name the right filters.
fn reindexed_group_stack(
    stack: Arc<crate::exo::ScriptStack>,
    source_index: usize,
    render_index: usize,
    target_midpoints: Arc<[i32]>,
) -> Arc<crate::exo::ScriptStack> {
    // The control's names and positions describe the filter stack whose script runs,
    // but `getvalue(..., section)` belongs to the target object's timeline. Section
    // origins therefore come from the target, not from the group control.
    let same_index = source_index == render_index;
    if same_index && stack.midpoints == target_midpoints {
        return stack;
    }
    let position = stack.positions.get(source_index).copied();
    if !same_index && position.is_none() {
        return stack;
    }
    let mut next = crate::exo::ScriptStack {
        names: stack.names.clone(),
        enabled: stack.enabled.clone(),
        positions: stack.positions.clone(),
        midpoints: target_midpoints,
    };
    if let Some(position) = position {
        if next.positions.len() <= render_index {
            next.positions.resize(render_index + 1, 0);
        }
        next.positions[render_index] = position;
    }
    Arc::new(next)
}

/// Builds the per-frame script plan for an `aviutl_script` clip. Every value is read
/// from the clip's own effect at the current frame, so a trackbar the importer animated
/// through keyframes feeds the script its interpolated value.
fn script_render_plan(effect: &EvaluatedEffect, inputs: &ScriptPlanInputs) -> ScriptRenderPlan {
    let value = |name| effect.params.get(name);
    let (tracks, checks) = script_values_at_frame(effect);
    let script_name = match value("exoScript") {
        Some(Value::String(name)) => name.clone(),
        _ => String::new(),
    };
    let body = value("scriptBody")
        .and_then(Value::as_str)
        .expect("selected runnable body")
        .to_owned();
    let mut string_params: BTreeMap<&str, String> = [
        "exoScriptParameter",
        "scriptDialog",
        "scriptModuleDir",
        "scriptModuleRoot",
    ]
    .into_iter()
    .filter_map(|name| {
        value(name)
            .and_then(Value::as_str)
            .map(|text| (name, text.to_owned()))
    })
    .collect();
    ScriptRenderPlan {
        options: crate::exo::ScriptOptions {
            layers: Some(inputs.layers.clone()),
            stack: inputs.stack.clone(),
            effect_index: effect.effect_index,
            track_modes: inputs.track_modes,
            filter_object: inputs.filter_object,
        },
        saving: inputs.saving,
        script_name,
        body,
        tracks,
        checks,
        param: string_params.remove("exoScriptParameter"),
        dialog: string_params.remove("scriptDialog"),
        module_dir: string_params.remove("scriptModuleDir"),
        module_root: string_params.remove("scriptModuleRoot"),
        module_code_page: value("scriptModuleCodePage").and_then(Value::as_i64),
        screen: inputs.screen,
        fps: inputs.fps,
        // ExEdit reports the 1-based UI layer; the importer already decremented.
        layer: inputs.layer + 1,
        object_id: i64::from(inputs.clip_id),
        frame: inputs.frame,
        totalframe: inputs.duration_frames.max(1),
        base: Some(crate::exo::ScriptBaseValues {
            curve: inputs.base_curve.clone(),
            x: f64::from(inputs.transform.x),
            y: f64::from(inputs.transform.y),
            z: f64::from(inputs.transform.z),
            rx: f64::from(inputs.transform.rotation_x),
            ry: f64::from(inputs.transform.rotation_y),
            rz: f64::from(inputs.transform.rotation_z),
            cx: f64::from(inputs.transform.pivot_x),
            cy: f64::from(inputs.transform.pivot_y),
            cz: f64::from(inputs.transform.pivot_z),
            // `obj.getvalue("zoom")` is 100-based, unlike `obj.zoom`'s 1.0.
            zoom: f64::from(inputs.transform.scale_percent),
            aspect: f64::from(inputs.transform.aspect),
            alpha: f64::from(inputs.transform.opacity),
        }),
        camera: inputs.camera,
        pixels: None,
    }
}

fn procedural_object_render_plan(
    clip_type: &str,
    relative_frame: i32,
    effects: &[EvaluatedEffect],
) -> Option<ProceduralObjectRenderPlan> {
    let effect = effects.iter().find(|effect| effect.id == clip_type)?;
    let value = |name| effect.params.get(name);
    let width = value_as_f64(value("sizeW"), 1_920.0).max(1.0) as f32;
    let height = value_as_f64(value("sizeH"), 1_080.0).max(1.0) as f32;
    let opacity = value_as_f64(value("opacity"), 1.0).clamp(0.0, 1.0) as f32;
    match clip_type {
        "track_line" => Some(ProceduralObjectRenderPlan::TrackLine(TrackLineRenderPlan {
            width,
            height,
            start_x: value_as_f64(value("startX"), -240.0) as f32,
            start_y: value_as_f64(value("startY"), 120.0) as f32,
            end_x: value_as_f64(value("endX"), 240.0) as f32,
            end_y: value_as_f64(value("endY"), -120.0) as f32,
            line_width: value_as_f64(value("lineWidth"), 8.0) as f32,
            dash_length: value_as_f64(value("dashLength"), 0.0) as f32,
            dash_space: value_as_f64(value("dashSpace"), 12.0) as f32,
            arrow: value_as_bool(value("arrow"), true),
            color: value_as_color(value("color"), "#ffffff"),
            opacity,
        })),
        "star" => Some(ProceduralObjectRenderPlan::ParticleField(
            ParticleFieldRenderPlan {
                width,
                height,
                count: value_as_f64(value("count"), 120.0)
                    .round()
                    .clamp(1.0, 2_000.0) as u32,
                speed: value_as_f64(value("speed"), 1.0) as f32,
                particle_size: value_as_f64(value("particleSize"), 4.0) as f32,
                spread: value_as_f64(value("spread"), 1.0) as f32,
                seed: value_as_f64(value("seed"), 1.0).round() as i32,
                color: value_as_color(value("color"), "#ffffff"),
                opacity,
                relative_frame,
            },
        )),
        "radial_lines" => Some(ProceduralObjectRenderPlan::RadialLines(
            RadialLinesRenderPlan {
                width,
                height,
                line_count: value_as_f64(value("lineCount"), 128.0)
                    .round()
                    .clamp(1.0, 512.0) as u32,
                min_length: value_as_f64(value("minLength"), 760.0) as f32,
                max_length: value_as_f64(value("maxLength"), 1_500.0) as f32,
                thickness: value_as_f64(value("thickness"), 5.0) as f32,
                randomness: value_as_f64(value("randomness"), 0.75) as f32,
                center_x: value_as_f64(value("centerX"), 0.0) as f32,
                center_y: value_as_f64(value("centerY"), 0.0) as f32,
                spin_speed: value_as_f64(value("spinSpeed"), 0.0) as f32,
                seed: value_as_f64(value("seed"), 1.0).round() as i32,
                color: value_as_color(value("color"), "#ffffff"),
                opacity,
                relative_frame,
            },
        )),
        "flare" | "lens_flare_object" => {
            let (default_radius, default_strength, default_ghosts, default_color) =
                if clip_type == "flare" {
                    (90.0, 1.3, 0.0, "#ffd1a3")
                } else {
                    (180.0, 1.0, 4.0, "#fff2aa")
                };
            Some(ProceduralObjectRenderPlan::LensFlare(LensFlareRenderPlan {
                width,
                height,
                center_x: value_as_f64(value("centerX"), 0.0) as f32,
                center_y: value_as_f64(value("centerY"), 0.0) as f32,
                radius: value_as_f64(value("radius"), default_radius).max(0.0) as f32,
                strength: value_as_f64(value("strength"), default_strength).max(0.0) as f32,
                ghosts: value_as_f64(value("ghosts"), default_ghosts)
                    .round()
                    .clamp(0.0, 16.0) as u32,
                color: value_as_color(value("color"), default_color),
                opacity,
            }))
        }
        _ => None,
    }
}

fn evaluated_group_control(
    clip_index: usize,
    clip: &CachedClip,
    current_frame: i32,
) -> Option<EvaluatedGroupControl> {
    if clip.clip_type != "GroupControl" {
        return None;
    }
    let relative_frame = current_frame.saturating_sub(clip.start_frame).max(0);
    let effect = clip
        .effects
        .iter()
        .find(|effect| effect.enabled && effect.id == "GroupControl")?;
    Some(EvaluatedGroupControl {
        clip_index,
        layer: clip.layer,
        layer_count: effect
            .float_or("layerCount", 1.0, relative_frame)
            .round()
            .max(1.0) as i32,
        x: f64::from(effect.float_or("x", 0.0, relative_frame)),
        y: f64::from(effect.float_or("y", 0.0, relative_frame)),
        z: f64::from(effect.float_or("z", 0.0, relative_frame)),
        scale: f64::from(effect.float_or("scale", 100.0, relative_frame)) / 100.0,
        rotation_x: f64::from(effect.float_or("rotationX", 0.0, relative_frame)),
        rotation_y: f64::from(effect.float_or("rotationY", 0.0, relative_frame)),
        rotation_z: f64::from(effect.float_or("rotationZ", 0.0, relative_frame)),
        opacity: effect.float_or("opacity", 1.0, relative_frame),
        inherits_upper: effect.flag_or("inheritsUpper", true, relative_frame),
        group: clip.group,
        // A saved native project without this parameter predates the checkbox; it
        // used layer range alone, so absence keeps that legacy behaviour. Classic
        // imports always write the checkbox value explicitly.
        same_group_only: effect.flag_or("sameGroupOnly", false, relative_frame),
    })
}

fn evaluated_camera_control(
    clip: &CachedClip,
    current_frame: i32,
    scene_height: i32,
) -> Option<CameraRenderPlan> {
    if !matches!(clip.clip_type.as_str(), "camera_control" | "camera") {
        return None;
    }
    let relative_frame = current_frame.saturating_sub(clip.start_frame).max(0);
    let current = clip
        .effects
        .iter()
        .find(|effect| effect.enabled && effect.id == "camera_control");
    let legacy = clip
        .effects
        .iter()
        .find(|effect| effect.enabled && effect.id == "camera");
    current.or(legacy)?;
    let parameter = |name: &str, fallback: f32| {
        current
            .filter(|effect| effect.params.contains_key(name) || effect.tracks.contains_key(name))
            .or_else(|| {
                legacy.filter(|effect| {
                    effect.params.contains_key(name) || effect.tracks.contains_key(name)
                })
            })
            .map_or(fallback, |effect| effect.float(name, relative_frame))
    };
    let field_of_view_degrees = parameter("fov", 30.0).clamp(1.0, 170.0);
    let default_distance =
        scene_height.max(1) as f32 / (2.0 * (field_of_view_degrees.to_radians() / 2.0).tan());
    Some(CameraRenderPlan {
        position_x: parameter("x", 0.0),
        position_y: -parameter("y", 0.0),
        position_z: default_distance + parameter("z", 0.0),
        target_x: parameter("tx", 0.0),
        target_y: -parameter("ty", 0.0),
        target_z: parameter("tz", 0.0),
        roll_degrees: parameter("roll", 0.0),
        field_of_view_degrees,
    })
}

/// The scene camera a script on this layer sees, or none when no camera targets it.
///
/// Outside a camera's target range, Lua reports camera mode zero and supplies
/// ExEdit's default view parameters without enabling a scene camera.
fn script_camera_at(
    camera_targets: Option<(i32, i32)>,
    layer: i32,
    camera: &Option<CameraRenderPlan>,
) -> Option<crate::exo::ScriptCamera> {
    let covered = camera_covers(camera_targets, layer);
    if !covered {
        return None;
    }
    let camera = camera.as_ref()?;
    Some(crate::exo::ScriptCamera {
        x: f64::from(camera.position_x),
        y: f64::from(camera.position_y),
        z: f64::from(camera.position_z),
        tx: f64::from(camera.target_x),
        ty: f64::from(camera.target_y),
        tz: f64::from(camera.target_z),
        roll: f64::from(camera.roll_degrees),
        fov: f64::from(camera.field_of_view_degrees),
    })
}

/// Whether a camera control's target range contains a layer.
fn camera_covers(camera: Option<(i32, i32)>, layer: i32) -> bool {
    camera.is_some_and(|(camera_layer, layer_count)| {
        layer > camera_layer && layer <= camera_layer.saturating_add(layer_count)
    })
}

/// Control objects keep their own coordinates; AviUtl2's layer settings only
/// move media objects.
fn is_control_object(clip_type: &str) -> bool {
    matches!(
        clip_type,
        "camera" | "camera_control" | "GroupControl" | "frame_buffer"
    )
}

/// Active group controls also carry filters, and ExEdit applies them to every
/// object in their layer range (not only the transform fields). Merge those
/// filters into the target's evaluated stack for this frame.
fn append_group_control_effects(
    effects: &mut Vec<EvaluatedEffect>,
    clip: &CachedClip,
    group_controls: &[EvaluatedGroupControl],
    clips: &[CachedClip],
    current_frame: i32,
) {
    if matches!(
        clip.clip_type.as_str(),
        "GroupControl" | "camera_control" | "camera"
    ) {
        return;
    }
    let mut next_index = effects
        .iter()
        .map(|effect| effect.effect_index.saturating_add(1))
        .max()
        .unwrap_or(0)
        .max(effects.len());
    for control in effective_group_controls(clip.layer, clip.group, group_controls) {
        let group_clip = &clips[control.clip_index];
        let relative_frame = current_frame.saturating_sub(group_clip.start_frame).max(0);
        for (source_index, source) in group_clip.effects.iter().enumerate() {
            if !source.enabled
                || !source.known
                || matches!(source.id.as_str(), "GroupControl" | "transform")
            {
                continue;
            }
            let mut params = BTreeMap::new();
            for name in &source.all_keys {
                params.insert(name.clone(), source.value(name, relative_frame));
            }
            effects.push(EvaluatedEffect {
                effect_index: next_index,
                id: source.id.clone(),
                params,
                group_source: Some((control.clip_index, source_index)),
            });
            next_index = next_index.saturating_add(1);
        }
    }
}

/// Group controls that actually reach a layer, after the inheritance barrier:
/// a control with 上位グループ制御の影響を受ける off stops every control above
/// it from affecting the layers it covers. The list is already ordered by layer.
fn effective_group_controls(
    layer: i32,
    group: Option<i32>,
    controls: &[EvaluatedGroupControl],
) -> Vec<&EvaluatedGroupControl> {
    let mut active = Vec::new();
    for control in controls {
        if control.layer >= layer || layer > control.layer.saturating_add(control.layer_count) {
            continue;
        }
        if control.same_group_only && control.group != group {
            continue;
        }
        if !control.inherits_upper {
            active.clear();
        }
        active.push(control);
    }
    active
}

fn apply_group_controls(
    transform: &mut EvaluatedTransform,
    layer: i32,
    group: Option<i32>,
    controls: &[EvaluatedGroupControl],
) -> [f64; 16] {
    let active = effective_group_controls(layer, group, controls);
    if active.is_empty() {
        return identity_matrix();
    }
    let mut matrix = identity_matrix();
    for control in active {
        matrix = multiply_matrix(matrix, translation_matrix(control.x, control.y, control.z));
        matrix = multiply_matrix(matrix, rotation_x_matrix(control.rotation_x.to_radians()));
        matrix = multiply_matrix(matrix, rotation_y_matrix(control.rotation_y.to_radians()));
        matrix = multiply_matrix(matrix, rotation_z_matrix(control.rotation_z.to_radians()));
        matrix = multiply_matrix(
            matrix,
            scale_matrix(control.scale, control.scale, control.scale),
        );
        transform.rotation_x += control.rotation_x as f32;
        transform.rotation_y += control.rotation_y as f32;
        transform.rotation_z += control.rotation_z as f32;
        transform.opacity *= control.opacity;
        // The matrix above places the already-scaled child offset correctly, but
        // normal object rendering reads scale_percent directly from the transform.
        transform.scale_percent = (f64::from(transform.scale_percent) * control.scale) as f32;
    }
    matrix = multiply_matrix(
        matrix,
        translation_matrix(
            f64::from(transform.x),
            f64::from(transform.y),
            f64::from(transform.z),
        ),
    );
    transform.x = matrix[12] as f32;
    transform.y = matrix[13] as f32;
    transform.z = matrix[14] as f32;
    matrix
}

fn identity_matrix() -> [f64; 16] {
    [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

fn multiply_matrix(left: [f64; 16], right: [f64; 16]) -> [f64; 16] {
    let mut result = [0.0; 16];
    for column in 0..4 {
        for row in 0..4 {
            result[column * 4 + row] = (0..4)
                .map(|index| left[index * 4 + row] * right[column * 4 + index])
                .sum();
        }
    }
    result
}

fn translation_matrix(x: f64, y: f64, z: f64) -> [f64; 16] {
    let mut matrix = identity_matrix();
    matrix[12] = x;
    matrix[13] = y;
    matrix[14] = z;
    matrix
}

fn scale_matrix(x: f64, y: f64, z: f64) -> [f64; 16] {
    [
        x, 0.0, 0.0, 0.0, 0.0, y, 0.0, 0.0, 0.0, 0.0, z, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

fn rotation_x_matrix(radians: f64) -> [f64; 16] {
    let (sine, cosine) = radians.sin_cos();
    [
        1.0, 0.0, 0.0, 0.0, 0.0, cosine, sine, 0.0, 0.0, -sine, cosine, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

fn rotation_y_matrix(radians: f64) -> [f64; 16] {
    let (sine, cosine) = radians.sin_cos();
    [
        cosine, 0.0, -sine, 0.0, 0.0, 1.0, 0.0, 0.0, sine, 0.0, cosine, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

fn rotation_z_matrix(radians: f64) -> [f64; 16] {
    let (sine, cosine) = radians.sin_cos();
    [
        cosine, sine, 0.0, 0.0, -sine, cosine, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

fn nested_scene_render_plan(
    clip_type: &str,
    relative_frame: i32,
    effects: &[EvaluatedEffect],
    parent_fps: f64,
    scene_timing: &HashMap<i32, (i32, f64)>,
) -> Option<NestedSceneRenderPlan> {
    if clip_type != "scene" {
        return None;
    }
    let effect = effects.iter().find(|effect| effect.id == "scene")?;
    let value = |name| effect.params.get(name);
    let target_scene_id = value_as_f64(value("targetSceneId"), -1.0).round() as i32;
    let (duration, target_fps) = *scene_timing.get(&target_scene_id)?;
    let speed = value_as_f64(value("speed"), 1.0);
    let offset = value_as_f64(value("offset"), 0.0).floor();
    let fps_ratio =
        if parent_fps.is_finite() && parent_fps > 0.0 && target_fps.is_finite() && target_fps > 0.0
        {
            target_fps / parent_fps
        } else {
            1.0
        };
    let target_position = f64::from(relative_frame) * speed * fps_ratio + offset;
    let target_frame = target_position.floor();
    Some(NestedSceneRenderPlan {
        target_scene_id,
        target_frame: target_frame.clamp(0.0, f64::from(duration.saturating_sub(1).max(0))) as i32,
        target_position,
        speed,
        opacity: value_as_f64(value("opacity"), 1.0).clamp(0.0, 1.0) as f32,
    })
}

fn media_playback_plan(
    clip_type: &str,
    relative_frame: i32,
    fallback_fps: f64,
    effects: &[EvaluatedEffect],
) -> Option<MediaPlaybackPlan> {
    let kind = match clip_type {
        "image" => MediaKind::Image,
        "video" => MediaKind::Video,
        _ => return None,
    };
    let effect = effects.iter().find(|effect| effect.id == clip_type)?;
    let path = effect
        .params
        .get("path")
        .map(payload)
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())?
        .to_owned();
    let direct_mode = effect
        .params
        .get("playMode")
        .map(payload)
        .and_then(Value::as_str)
        .and_then(playback_mode)
        == Some(PlaybackMode::Direct);
    Some(MediaPlaybackPlan {
        kind,
        path,
        relative_frame,
        direct_mode,
        start_frame: value_as_f64(effect.params.get("startFrame"), 0.0),
        direct_frame: value_as_f64(effect.params.get("directFrame"), 0.0),
        speed_percent: value_as_f64(effect.params.get("speed"), 100.0),
        opacity: value_as_f64(effect.params.get("opacity"), 1.0) as f32,
        fallback_fps,
    })
}

fn audio_source_path(
    clip_type: &str,
    effects: &[CachedEffect],
    relative_frame: i32,
) -> Option<String> {
    let parameter = match clip_type {
        "audio" => "source",
        "video" => "path",
        _ => return None,
    };
    effects
        .iter()
        .find(|effect| effect.enabled && effect.id == clip_type)
        .map(|effect| effect.value(parameter, relative_frame))
        .as_ref()
        .map(payload)
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
}

fn evaluated_audio_plugins(
    plugins: &[CachedEffect],
    relative_frame: i32,
) -> Vec<EvaluatedAudioPlugin> {
    plugins
        .iter()
        .map(|plugin| EvaluatedAudioPlugin {
            id: plugin.id.clone(),
            enabled: plugin.enabled,
            params: plugin
                .all_keys
                .iter()
                .map(|name| (name.clone(), plugin.value(name, relative_frame)))
                .collect(),
            extra: plugin.extra.clone(),
        })
        .collect()
}

fn audio_layer_plan(
    output: AudioBakeOutput,
    source_path: Option<String>,
    plugins: Vec<EvaluatedAudioPlugin>,
) -> AudioLayerPlan {
    AudioLayerPlan {
        clip_id: output.clip_id,
        nested_timing: None,
        source_path,
        start_frame: output.start_frame,
        duration_frames: output.duration_frames,
        source_start_time: output.source_start_time,
        playback_speed: output.playback_speed,
        direct_time: output.direct_time,
        volume: output.volume,
        master_volume: output.master_volume,
        pan: output.pan,
        fade_in_seconds: output.fade_in_seconds,
        fade_out_seconds: output.fade_out_seconds,
        mute: output.mute != 0,
        solo: output.solo != 0,
        limiter: output.limiter != 0,
        direct_mode: output.direct_mode != 0,
        plugins,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_bzy2() -> f64 {
        1.0
    }

    fn default_bzx2() -> f64 {
        0.66
    }

    fn default_bzx1() -> f64 {
        0.33
    }

    fn default_interpolation() -> String {
        "linear".to_owned()
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct KeyframeInput {
        #[serde(default)]
        frame: i32,
        #[serde(default)]
        value: Value,
        #[serde(default = "default_interpolation", rename = "interp")]
        interpolation: String,
        #[serde(default = "default_bzx1")]
        bzx1: f64,
        #[serde(default)]
        bzy1: f64,
        #[serde(default = "default_bzx2")]
        bzx2: f64,
        #[serde(default = "default_bzy2")]
        bzy2: f64,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct EffectInput {
        #[serde(default)]
        id: String,
        /// Display name, which `Effect.Param` references match.
        #[serde(default)]
        name: String,
        /// Unknown fields ride along, including the `expressions` map.
        #[serde(flatten)]
        extra: ExtraFields,
        #[serde(default = "default_enabled")]
        enabled: bool,
        #[serde(default)]
        known: bool,
        #[serde(default)]
        params: BTreeMap<String, Value>,
        #[serde(default)]
        keyframes: BTreeMap<String, Vec<KeyframeInput>>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ClipInput {
        id: i32,
        #[serde(default)]
        layer: i32,
        #[serde(default)]
        start_frame: i32,
        #[serde(default)]
        duration_frames: i32,
        #[serde(default)]
        clip_by_upper_object: bool,
        #[serde(default)]
        group: Option<i32>,
        #[serde(default, rename = "type")]
        clip_type: String,
        #[serde(default)]
        effects: Vec<EffectInput>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct SceneInput {
        fps: f64,
        #[serde(default = "default_scene_width")]
        width: i32,
        #[serde(default = "default_scene_height")]
        height: i32,
        #[serde(default = "default_max_clip_id")]
        max_clip_id: i32,
        #[serde(default)]
        clips: Vec<ClipInput>,
        #[serde(default)]
        layer_settings: Vec<LayerSettingDocument>,
    }

    fn default_enabled() -> bool {
        true
    }

    fn default_scene_height() -> i32 {
        1080
    }

    fn default_scene_width() -> i32 {
        1920
    }

    fn default_max_clip_id() -> i32 {
        4096
    }

    use serde_json::Map;

    use serde::Deserialize;

    fn keyframe_point(keyframe: KeyframeInput) -> Value {
        let mut point = Map::new();
        point.insert("frame".to_owned(), Value::from(keyframe.frame));
        point.insert("value".to_owned(), keyframe.value);
        let custom = keyframe.interpolation == "custom";
        point.insert("interp".to_owned(), Value::String(keyframe.interpolation));
        if custom {
            point.insert(
                "points".to_owned(),
                Value::Array(
                    [
                        keyframe.bzx1,
                        keyframe.bzy1,
                        keyframe.bzx2,
                        keyframe.bzy2,
                        1.0,
                        1.0,
                    ]
                    .into_iter()
                    .map(Value::from)
                    .collect(),
                ),
            );
        }
        Value::Object(point)
    }

    impl BakePlan {
        fn parse(input: &[u8]) -> Result<Self, ()> {
            let input: SceneInput = serde_json::from_slice(input).map_err(|_| ())?;
            if input.max_clip_id <= 0 {
                return Err(());
            }
            let fps = input.fps;
            let max_clip_id = input.max_clip_id;
            let clips = input
                .clips
                .into_iter()
                .filter(|clip| clip.id >= 0 && clip.id < max_clip_id)
                .map(|clip| CachedClip::new(clip, fps))
                .collect();
            let layer_settings = input
                .layer_settings
                .iter()
                .map(|setting| (setting.layer, LayerSetting::from_document(setting)))
                .collect();
            Ok(Self::from_clips(
                fps,
                input.width,
                input.height,
                0,
                clips,
                HashMap::new(),
                layer_settings,
            ))
        }
    }

    impl CachedClip {
        fn new(input: ClipInput, fps: f64) -> Self {
            let effects = input
                .effects
                .into_iter()
                .map(|effect| CachedEffect::new(effect, input.duration_frames, fps))
                .collect();
            Self {
                clip_id: input.id,
                layer: input.layer,
                start_frame: input.start_frame,
                duration_frames: input.duration_frames,
                end_frame: input
                    .start_frame
                    .saturating_add(input.duration_frames.max(0)),
                midpoints: Arc::default(),
                clip_by_upper_object: input.clip_by_upper_object,
                group: input.group,
                clip_type: input.clip_type,
                audio_plugins: Vec::new(),
                effects,
            }
        }
    }

    impl CachedEffect {
        fn new(input: EffectInput, duration: i32, fps: f64) -> Self {
            let mut all_keys: BTreeSet<String> = input.params.keys().cloned().collect();
            all_keys.insert("time".to_owned());
            let mut tracks = BTreeMap::new();
            for (name, keyframes) in input.keyframes {
                all_keys.insert(name.clone());
                let fallback = input.params.get(&name).cloned().unwrap_or(Value::Null);
                tracks.insert(name, ResolvedTrack::new(keyframes, fallback, duration));
            }
            let numeric_track_count = tracks.values().filter(|track| track.numeric).count();
            let expressions = expressions_from_extra(&input.extra);
            Self {
                id: input.id,
                name: input.name,
                enabled: input.enabled,
                known: input.known,
                fps,
                params: input.params,
                extra: input.extra,
                tracks,
                all_keys: all_keys.into_iter().collect(),
                numeric_track_count,
                last_numeric_frame: None,
                numeric_values: BTreeMap::new(),
                resolved_expressions: BTreeMap::new(),
                expressions,
            }
        }
    }

    impl ResolvedTrack {
        fn new(keyframes: Vec<KeyframeInput>, fallback: Value, duration: i32) -> Self {
            let mut start = Map::new();
            start.insert("frame".to_owned(), Value::from(0));
            start.insert("value".to_owned(), fallback.clone());
            start.insert("interp".to_owned(), Value::String("none".to_owned()));
            let mut points = Vec::new();
            for keyframe in keyframes {
                let point = keyframe_point(keyframe);
                if point
                    .as_object()
                    .and_then(|point| point.get("frame"))
                    .and_then(Value::as_i64)
                    .is_some_and(|frame| frame <= 0)
                {
                    start = point.as_object().cloned().unwrap_or_default();
                } else {
                    points.push(point);
                }
            }
            let track = Value::Object(Map::from_iter([
                ("start".to_owned(), Value::Object(start)),
                ("points".to_owned(), Value::Array(points)),
            ]));
            Self::from_document_track(&track, fallback, duration)
        }
    }
    use serde_json::json;

    fn scene_json() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "fps": 60.0,
            "maxClipId": 4096,
            "clips": [{
                "id": 7,
                "layer": 3,
                "startFrame": 10,
                "durationFrames": 100,
                "clipByUpperObject": true,
                "type": "video",
                "effects": [{
                    "id": "transform",
                    "enabled": true,
                    "known": true,
                    "params": {"x": 1.0, "scale": 125.0, "opacity": 0.75, "tint": "#80402010"},
                    "keyframes": {"x": [
                        {"frame": 0, "value": 0.0, "interp": "linear"},
                        {"frame": 100, "value": 100.0, "interp": "linear"}
                    ]}
                }, {
                    "id": "audio",
                    "enabled": true,
                    "known": false,
                    "params": {"playMode": "direct", "directTime": 3.0, "volume": 0.5, "limiter": true},
                    "keyframes": {}
                }]
            }]
        }))
        .expect("serialize scene fixture")
    }

    /// A project written before the aspect unit was corrected stores the panel
    /// percentage (100 = square). The compositor multiplies by `1.0 + aspect`,
    /// so forwarding 100 would stretch the object 101x wide.
    #[test]
    fn a_persisted_percentage_aspect_is_clamped_before_the_compositor() {
        let aspect_at = |aspect: f64| {
            let input = json!({
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 10.0, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "duration": 300}],
                "clips": [{
                    "id": 1, "sceneId": 1, "type": "text", "start": 0, "duration": 60,
                    "layer": 0, "params": {}, "audioPlugins": [],
                    "effects": [
                        {"id": "transform", "name": "Transform", "enabled": true,
                         "params": {"aspect": aspect}},
                        {"id": "text", "name": "Text", "enabled": true,
                         "params": {"text": "hello"}}
                    ]
                }]
            });
            let bytes = serde_json::to_vec(&input).expect("serialize project fixture");
            let document = crate::project::parse_project_document(&bytes).expect("project parses");
            let mut plan = SceneRenderPlan::from_document(&document, 1).expect("scene plan");
            plan.evaluate(0).layers[0].transform.aspect
        };

        // A stale percentage is clamped into the documented range instead of
        // reaching `1.0 + aspect` as a hundred.
        assert_eq!(aspect_at(100.0), 1.0);
        assert_eq!(aspect_at(-100.0), -1.0);
        // Values already inside the range pass through untouched.
        assert_eq!(aspect_at(0.5), 0.5);
        assert_eq!(aspect_at(0.0), 0.0);
    }

    #[test]
    fn builds_scene_outputs_and_reuses_numeric_frame_cache() {
        let mut plan = BakePlan::parse(&scene_json()).expect("valid plan");
        assert_eq!(plan.effect_count, 2);
        let key = EvaluationKey { current_frame: 60 };
        let first = plan.compute_frame(key);
        assert_eq!(first.layers.len(), 1);
        assert_eq!(first.audio.len(), 1);
        assert_eq!(first.layers[0].transform.x, 50.0);
        assert_eq!(first.layers[0].transform.scale_percent, 125.0);
        assert_eq!(first.audio[0].direct_time, 3.0);
        assert_eq!(first.audio[0].volume, 0.5);
        let transform = first.layers[0]
            .effects
            .iter()
            .find(|effect| effect.id == "transform")
            .expect("transform effect");
        assert_eq!(transform.params["tint"], json!("#80402010"));

        let repeated = plan.compute_frame(key);
        assert_eq!(repeated.layers.len(), 1);
        assert_eq!(repeated.layers[0].transform.x, 50.0);
    }

    #[test]
    fn references_resolve_to_sibling_parameters_and_values() {
        let bytes = serde_json::to_vec(&json!({
            "fps": 60.0,
            "maxClipId": 16,
            "clips": [{
                "id": 1,
                "layer": 0,
                "startFrame": 0,
                "durationFrames": 120,
                "type": "video",
                "effects": [
                    {
                        "id": "blur",
                        "name": "Blur",
                        "enabled": true,
                        "known": true,
                        "params": {"size": 4.0, "x": 7.0}
                    },
                    {
                        "id": "transform",
                        "enabled": true,
                        "known": true,
                        "params": {
                            "x": "=Blur.$",
                            "y": "=x*2 + 1",
                            "rotationZ": "=Blur.size * 3",
                            "scale": "=@clamp(Blur.size * 10, 0, 20)"
                        }
                    }
                ]
            }]
        }))
        .expect("serialize scene fixture");
        let mut plan = BakePlan::parse(&bytes).expect("valid plan");
        let output = plan.compute_frame(EvaluationKey { current_frame: 0 });
        let transform = output.layers[0]
            .effects
            .iter()
            .find(|effect| effect.id == "transform")
            .expect("transform effect");
        // `$` expands to this parameter's name on the referenced effect.
        assert_eq!(transform.params["x"], json!(7.0));
        assert_eq!(transform.params["y"], json!(15.0));
        // Another effect of the same object is reachable by display name.
        assert_eq!(transform.params["rotationZ"], json!(12.0));
        // `@clamp` is the rule-based alias for the Lua helper.
        assert_eq!(transform.params["scale"], json!(20.0));
    }

    #[test]
    fn unresolvable_references_and_cycles_keep_the_literal_fallback() {
        let bytes = serde_json::to_vec(&json!({
            "fps": 60.0,
            "maxClipId": 16,
            "clips": [{
                "id": 1,
                "layer": 0,
                "startFrame": 0,
                "durationFrames": 60,
                "type": "video",
                "effects": [{
                    "id": "transform",
                    "enabled": true,
                    "known": true,
                    "params": {
                        "x": "=layer1.X + 1",
                        "y": "=missing * 2",
                        "scale": 100.0
                    }
                }]
            }, {
                "id": 2,
                "layer": 1,
                "startFrame": 0,
                "durationFrames": 60,
                "type": "video",
                "effects": [{
                    "id": "blur",
                    "enabled": true,
                    "known": true,
                    "params": {"a": "=b + 1", "b": "=a + 1"}
                }]
            }]
        }))
        .expect("serialize scene fixture");
        let mut plan = BakePlan::parse(&bytes).expect("valid plan");
        let output = plan.compute_frame(EvaluationKey { current_frame: 0 });
        let transform = output.layers[0]
            .effects
            .iter()
            .find(|effect| effect.id == "transform")
            .expect("transform effect");
        assert_eq!(transform.params["x"], json!("=layer1.X + 1"));
        assert_eq!(transform.params["y"], json!("=missing * 2"));
        let blur = output.layers[1]
            .effects
            .iter()
            .find(|effect| effect.id == "blur")
            .expect("blur effect");
        assert_eq!(blur.params["a"], json!("=b + 1"));
        assert_eq!(blur.params["b"], json!("=a + 1"));
    }

    #[test]
    fn references_reach_other_layers_by_number_and_by_name() {
        let bytes = serde_json::to_vec(&json!({
            "fps": 60.0,
            "maxClipId": 32,
            "layerSettings": [{"layer": 1, "name": "Titles"}],
            "clips": [
                {
                    "id": 1,
                    "layer": 0,
                    "startFrame": 0,
                    "durationFrames": 60,
                    "type": "video",
                    "effects": [{
                        "id": "transform",
                        "enabled": true,
                        "known": true,
                        "params": {
                            "x": "=layer1.Blur.size + 1",
                            "y": "=Titles.Blur.size * 2"
                        }
                    }]
                },
                {
                    "id": 2,
                    "layer": 1,
                    "startFrame": 0,
                    "durationFrames": 60,
                    "type": "video",
                    "effects": [{
                        "id": "blur",
                        "name": "Blur",
                        "enabled": true,
                        "known": true,
                        "params": {"size": 4.0}
                    }]
                }
            ]
        }))
        .expect("serialize scene fixture");
        let mut plan = BakePlan::parse(&bytes).expect("valid plan");
        let output = plan.compute_frame(EvaluationKey { current_frame: 0 });
        let transform = output.layers[0]
            .effects
            .iter()
            .find(|effect| effect.id == "transform")
            .expect("transform effect");
        assert_eq!(transform.params["x"], json!(5.0));
        assert_eq!(transform.params["y"], json!(8.0));
    }

    #[test]
    fn above_and_under_count_layers_relative_to_the_referencing_clip() {
        let clips = [0_i32, 2, 4, 6]
            .into_iter()
            .map(|layer| {
                let id = layer + 1;
                let position = f64::from(layer + 1) * 10.0;
                json!({
                    "id": id,
                    "layer": layer,
                    "startFrame": 0,
                    "durationFrames": 60,
                    "type": "video",
                    "effects": if layer == 2 {
                        json!([{
                            "id": "transform",
                            "enabled": true,
                            "known": true,
                            "params": {
                                "x": "=above.x",
                                "y": "=under.x",
                                "z": "=above2.x"
                            }
                        }])
                    } else {
                        json!([{
                            "id": "transform",
                            "enabled": true,
                            "known": true,
                            "params": {"x": position}
                        }])
                    }
                })
            })
            .collect::<Vec<_>>();
        let bytes = serde_json::to_vec(&json!({
            "fps": 60.0,
            "maxClipId": 32,
            "clips": clips
        }))
        .expect("serialize scene fixture");
        let mut plan = BakePlan::parse(&bytes).expect("valid plan");
        let output = plan.compute_frame(EvaluationKey { current_frame: 0 });
        let transform = output
            .layers
            .iter()
            .flat_map(|layer| layer.effects.iter())
            .find(|effect| effect.id == "transform" && effect.params.contains_key("y"))
            .expect("transform effect");
        // Layers 4 and 6 are above layer 2, layer 0 is below it.
        assert_eq!(transform.params["x"], json!(50.0));
        assert_eq!(transform.params["y"], json!(10.0));
        assert_eq!(transform.params["z"], json!(70.0));
    }

    #[test]
    fn expressions_stored_beside_values_keep_the_numeric_fallback() {
        let bytes = serde_json::to_vec(&json!({
            "fps": 60.0,
            "maxClipId": 16,
            "clips": [{
                "id": 1,
                "layer": 0,
                "startFrame": 0,
                "durationFrames": 60,
                "type": "video",
                "effects": [{
                    "id": "blur",
                    "name": "Blur",
                    "enabled": true,
                    "known": true,
                    "params": {"size": 5.0, "quality": 2.0},
                    "expressions": {"quality": "size * 2"},
                    "keyframes": {"size": [
                        {"frame": 0, "value": 5.0, "interp": "linear"},
                        {"frame": 60, "value": 9.0, "interp": "linear"}
                    ]}
                }]
            }]
        }))
        .expect("serialize scene fixture");
        let mut plan = BakePlan::parse(&bytes).expect("valid plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 30 });
        let blur = &frame.layers[0].effects[0];
        // The reference follows the keyframe value at this frame (7), not the
        // parameter's stored literal (5).
        assert_eq!(blur.params["quality"], json!(14.0));
    }

    #[test]
    fn reference_substitution_leaves_unknown_text_alone() {
        let mut resolve = |chain: &str| match chain {
            "X" => Some(3.0),
            "$" => Some(0.5),
            "blur.size" => Some(12.0),
            _ => None,
        };
        assert_eq!(substitute_references("X*2 + 1", &mut resolve), "(3)*2 + 1");
        assert_eq!(
            substitute_references("@clamp(X, 0, 20)", &mut resolve),
            "clamp((3), 0, 20)"
        );
        assert_eq!(
            substitute_references("blur.size - $", &mut resolve),
            "(12) - (0.5)"
        );
        // A negative value has to stay parenthesised: Lua reads `-5^2` as
        // `-(5^2)`, so an unparenthesised reference would flip the sign of a
        // power expression.
        let mut negative = |chain: &str| (chain == "X").then_some(-5.0);
        assert_eq!(substitute_references("X^2", &mut negative), "(-5)^2");
        // Unknown chains and decimal numbers keep their text.
        assert_eq!(
            substitute_references("above.X + 1.5", &mut resolve),
            "above.X + 1.5"
        );
        // A reference chain directly after another one is still separate.
        assert_eq!(
            substitute_references("X+blur.size", &mut resolve),
            "(3)+(12)"
        );
    }

    #[test]
    fn expression_parameters_are_evaluated_per_frame_with_time_and_keyframe_value() {
        let bytes = serde_json::to_vec(&json!({
            "fps": 60.0,
            "maxClipId": 16,
            "clips": [{
                "id": 1,
                "layer": 0,
                "startFrame": 0,
                "durationFrames": 120,
                "type": "video",
                "effects": [{
                    "id": "transform",
                    "enabled": true,
                    "known": true,
                    "params": {"x": "=time*10", "y": "=value+2", "scale": 100.0},
                    "keyframes": {"y": [
                        {"frame": 0, "value": 0.0, "interp": "linear"},
                        {"frame": 120, "value": 120.0, "interp": "linear"}
                    ]}
                }]
            }]
        }))
        .expect("serialize scene fixture");
        let mut plan = BakePlan::parse(&bytes).expect("valid plan");
        let output = plan.compute_frame(EvaluationKey { current_frame: 60 });
        // `time` is seconds from the object start and `value` is the keyframe result:
        // at frame 60 of a 60 fps scene, x = 1.0 * 10 and y = 60 + 2.
        assert_eq!(output.layers[0].transform.x, 10.0);
        assert_eq!(output.layers[0].transform.y, 62.0);
        // A broken expression keeps the keyframe value instead of dropping the parameter.
        let bytes = serde_json::to_vec(&json!({
            "fps": 60.0,
            "maxClipId": 16,
            "clips": [{
                "id": 2,
                "layer": 0,
                "startFrame": 0,
                "durationFrames": 60,
                "type": "text",
                "effects": [{
                    "id": "transform",
                    "enabled": true,
                    "known": true,
                    "params": {"x": "=1 +", "scale": 100.0},
                    "keyframes": {"x": [
                        {"frame": 0, "value": 7.0, "interp": "linear"},
                        {"frame": 60, "value": 7.0, "interp": "linear"}
                    ]}
                }]
            }]
        }))
        .expect("serialize scene fixture");
        let mut plan = BakePlan::parse(&bytes).expect("valid plan");
        let output = plan.compute_frame(EvaluationKey { current_frame: 30 });
        assert_eq!(output.layers[0].transform.x, 7.0);
    }

    #[test]
    fn a_transform_that_omits_a_parameter_keeps_avutls_value() {
        // Objects saved by an importer, a script, or an older build can carry a
        // transform with only some of its parameters. Reading the absent ones as
        // zero drew the object at scale 0, which is invisible in the preview and in
        // an export while every parameter it does carry looks right.
        let bytes = serde_json::to_vec(&json!({
            "fps": 60.0,
            "maxClipId": 16,
            "clips": [{
                "id": 3,
                "layer": 0,
                "startFrame": 0,
                "durationFrames": 60,
                "clipByUpperObject": false,
                "type": "rect",
                "effects": [{
                    "id": "transform",
                    "enabled": true,
                    "known": true,
                    "params": {"x": 5.0},
                    "keyframes": {}
                }]
            }]
        }))
        .expect("serialize sparse transform fixture");
        let mut plan = BakePlan::parse(&bytes).expect("valid plan");
        let output = plan.compute_frame(EvaluationKey { current_frame: 30 });
        let layer = output.layers.first().expect("the clip renders");
        assert_eq!(layer.transform.x, 5.0);
        assert_eq!(
            layer.transform.scale_percent, 100.0,
            "a missing scale is 100 %, not 0 %"
        );
        assert_eq!(layer.transform.opacity, 1.0, "a missing opacity is opaque");
        assert_eq!(layer.transform.rotation_x, 0.0);
    }

    #[test]
    fn layer_settings_move_media_scale_audio_and_leave_camera_targets_alone() {
        let input = json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
            "scenes": [{
                "id": 1,
                "name": "Scene",
                "duration": 120,
                "layerSettings": [
                    {"layer": 1, "x": 10.0, "y": -5.0, "z": 2.0, "volumePercent": 50},
                    {"layer": 2, "x": 50.0},
                    {"layer": 3, "x": 100.0}
                ]
            }],
            "clips": [
                {"id": 1, "sceneId": 1, "type": "rect", "start": 0, "duration": 60,
                 "layer": 1, "params": {}, "audioPlugins": [],
                 "effects": [{
                    "id": "transform", "name": "Transform", "enabled": true,
                    "params": {"x": 5.0, "y": 1.0, "z": 0.0}
                 }]},
                {"id": 2, "sceneId": 1, "type": "audio", "start": 0, "duration": 60,
                 "layer": 1, "params": {}, "audioPlugins": [],
                 "effects": [{
                    "id": "audio", "name": "Audio", "enabled": true,
                    "params": {"path": "tone.wav", "volume": 2.0}
                 }]},
                {"id": 3, "sceneId": 1, "type": "rect", "start": 0, "duration": 60,
                 "layer": 3, "params": {}, "audioPlugins": [],
                 "effects": [{
                    "id": "transform", "name": "Transform", "enabled": true,
                    "params": {"x": 0.0}
                 }]},
                {"id": 4, "sceneId": 1, "type": "camera_control", "start": 0,
                 "duration": 60, "layer": 2, "params": {}, "audioPlugins": [],
                 "effects": [{
                    "id": "camera_control", "name": "Camera Control", "enabled": true,
                    "params": {"layerCount": 1, "fov": 30.0}
                 }]}
            ]
        });
        let bytes = serde_json::to_vec(&input).expect("serialize project fixture");
        let document = crate::project::parse_project_document(&bytes).expect("project parses");
        let mut plan = SceneRenderPlan::from_document(&document, 1).expect("scene plan builds");
        let frame = plan.evaluate(10);

        let media = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 1)
            .expect("media layer renders");
        // The object's own transform plus the layer's screen-space offset.
        assert_eq!(
            (media.transform.x, media.transform.y, media.transform.z),
            (15.0, -4.0, 2.0)
        );

        let audio = frame
            .audio
            .iter()
            .find(|audio| audio.clip_id == 2)
            .expect("audio layer renders");
        assert_eq!(audio.volume, 1.0, "2.0 object volume x 50 % layer volume");

        let camera_target = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 3)
            .expect("camera target renders");
        assert_eq!(
            camera_target.transform.x, 0.0,
            "a camera target keeps its own coordinates"
        );

        let camera = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 4)
            .expect("camera control renders");
        assert_eq!(
            camera.transform.x, 0.0,
            "control objects are never moved by layer settings"
        );
        assert!(frame.camera.is_some(), "the camera still reaches the scene");
    }

    #[test]
    fn text_control_characters_become_styled_runs_in_the_frame_plan() {
        let input = json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Scene", "duration": 120}],
            "clips": [{
                "id": 1,
                "sceneId": 1,
                "type": "text",
                "start": 0,
                "duration": 60,
                "layer": 0,
                "params": {},
                "audioPlugins": [],
                "effects": [{
                    "id": "text",
                    "name": "Text",
                    "enabled": true,
                    "params": {
                        "text": "A<#ff0000>red<s96>big",
                        "fontSize": 48,
                        "color": "#ffffff"
                    }
                }]
            }]
        });
        let bytes = serde_json::to_vec(&input).expect("serialize project fixture");
        let document = crate::project::parse_project_document(&bytes).expect("project parses");
        let mut plan = SceneRenderPlan::from_document(&document, 1).expect("scene plan builds");
        let frame = plan.evaluate(0);
        let text = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 1)
            .and_then(|layer| layer.text.as_ref())
            .expect("text layer renders");

        assert_eq!(text.content, "A<#ff0000>red<s96>big");
        assert_eq!(text.runs.len(), 3);
        assert_eq!(text.runs[0].text, "A");
        assert_eq!(
            (
                text.runs[0].color.red,
                text.runs[0].color.green,
                text.runs[0].color.blue
            ),
            (0xff, 0xff, 0xff)
        );
        assert_eq!(text.runs[1].text, "red");
        assert_eq!(
            (
                text.runs[1].color.red,
                text.runs[1].color.green,
                text.runs[1].color.blue
            ),
            (0xff, 0x00, 0x00)
        );
        assert_eq!(text.runs[2].text, "big");
        assert_eq!(text.runs[2].font_size, 96.0);
        // The style directives are not part of the drawn text.
        assert!(
            text.runs
                .iter()
                .all(|run| !run.text.contains('<') && !run.text.contains('>'))
        );
    }

    #[test]
    fn text_speed_and_clear_directives_follow_the_frame() {
        let input = json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 10, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Scene", "duration": 120}],
            "clips": [{
                "id": 1,
                "sceneId": 1,
                "type": "text",
                "start": 0,
                "duration": 60,
                "layer": 0,
                "params": {},
                "audioPlugins": [],
                "effects": [{
                    "id": "text",
                    "name": "Text",
                    "enabled": true,
                    "params": {
                        "text": "abcd",
                        "fontSize": 48,
                        "speed": 2
                    }
                }]
            }, {
                "id": 2,
                "sceneId": 1,
                "type": "text",
                "start": 0,
                "duration": 60,
                "layer": 1,
                "params": {},
                "audioPlugins": [],
                "effects": [{
                    "id": "text",
                    "name": "Text",
                    "enabled": true,
                    "params": {"text": "one<c1>two", "fontSize": 48}
                }]
            }]
        });
        let bytes = serde_json::to_vec(&input).expect("serialize project fixture");
        let document = crate::project::parse_project_document(&bytes).expect("project parses");
        let mut plan = SceneRenderPlan::from_document(&document, 1).expect("scene plan builds");

        let runs_at = |plan: &mut SceneRenderPlan, frame, clip_id| {
            plan.evaluate(frame)
                .layers
                .iter()
                .find(|layer| layer.clip_id == clip_id)
                .and_then(|layer| layer.text.as_ref())
                .map(|text| {
                    text.runs
                        .iter()
                        .map(|run| run.text.as_str())
                        .collect::<String>()
                })
                .unwrap_or_default()
        };

        // Two characters per second at 10 fps: one at 0 s, two at 0.5 s.
        assert_eq!(runs_at(&mut plan, 0, 1), "a");
        assert_eq!(runs_at(&mut plan, 5, 1), "ab");
        assert_eq!(runs_at(&mut plan, 10, 1), "abc");

        // The clear swaps the visible block at one second.
        assert_eq!(runs_at(&mut plan, 5, 2), "one");
        assert_eq!(runs_at(&mut plan, 10, 2), "two");
    }

    #[test]
    fn a_text_script_can_rotate_the_object_for_the_frame() {
        let input = json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 10, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Scene", "duration": 120}],
            "clips": [{
                "id": 1,
                "sceneId": 1,
                "type": "text",
                "start": 0,
                "duration": 60,
                "layer": 0,
                "params": {},
                "audioPlugins": [],
                "effects": [{
                    "id": "text",
                    "name": "Text",
                    "enabled": true,
                    "params": {"text": "<?obj.rz=obj.time*360?>spin", "fontSize": 48}
                }, {
                    "id": "transform",
                    "name": "Transform",
                    "enabled": true,
                    "params": {"x": 100, "rotationZ": 0}
                }]
            }]
        });
        let bytes = serde_json::to_vec(&input).expect("serialize project fixture");
        let document = crate::project::parse_project_document(&bytes).expect("project parses");
        let mut plan = SceneRenderPlan::from_document(&document, 1).expect("scene plan builds");
        let layer_at = |plan: &mut SceneRenderPlan, frame: i32| {
            plan.evaluate(frame)
                .layers
                .iter()
                .find(|layer| layer.clip_id == 1)
                .map(|layer| layer.transform)
                .expect("the text layer renders")
        };
        // 10 fps: frame 5 is half a second, so the script rotates by 180°.
        let half = layer_at(&mut plan, 5);
        assert_eq!(half.rotation_z, 180.0);
        assert_eq!(half.x, 100.0, "the object's own x is unchanged");
        let start = layer_at(&mut plan, 0);
        assert_eq!(start.rotation_z, 0.0, "the script follows the frame");
        assert_eq!(layer_at(&mut plan, 10).rotation_z, 360.0);
    }

    #[test]
    fn text_scripts_expand_before_control_characters_are_parsed() {
        let input = json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 10, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Scene", "duration": 120}],
            "clips": [{
                "id": 1,
                "sceneId": 1,
                "type": "text",
                "start": 0,
                "duration": 60,
                "layer": 0,
                "params": {},
                "audioPlugins": [],
                "effects": [{
                    "id": "text",
                    "name": "Text",
                    "enabled": true,
                    "params": {
                        "text": "A<?=2+3?>B<#ff0000>C",
                        "fontSize": 48,
                        "color": "#ffffff"
                    }
                }]
            }, {
                "id": 2,
                "sceneId": 1,
                "type": "text",
                "start": 0,
                "duration": 60,
                "layer": 1,
                "params": {},
                "audioPlugins": [],
                "effects": [{
                    "id": "text",
                    "name": "Text",
                    "enabled": true,
                    "params": {
                        "text": "<? mes(math.floor(obj.time)) ?>/<? mes(obj.totalframe) ?>/<? mes(obj.layer) ?>/<? mes(obj.frame_s) ?>/<? mes(obj.screen_w) ?>/<? mes(obj.scene_id) ?>",
                        "fontSize": 48
                    }
                }]
            }]
        });
        let bytes = serde_json::to_vec(&input).expect("serialize project fixture");
        let document = crate::project::parse_project_document(&bytes).expect("project parses");
        let mut plan = SceneRenderPlan::from_document(&document, 1).expect("scene plan builds");
        let frame = plan.evaluate(0);
        let text = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 1)
            .and_then(|layer| layer.text.as_ref())
            .expect("text layer renders");
        assert_eq!(text.content, "A5B<#ff0000>C");
        assert_eq!(text.runs.len(), 2);
        assert_eq!(text.runs[0].text, "A5B");
        assert_eq!(text.runs[1].text, "C");
        assert_eq!(
            (
                text.runs[1].color.red,
                text.runs[1].color.green,
                text.runs[1].color.blue
            ),
            (0xff, 0x00, 0x00)
        );

        // At 10 fps the 15th frame is 1.5 s, so the script prints 1 of 60; the
        // object context supplies its layer, start frame, screen and scene.
        let frame = plan.evaluate(15);
        let text = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 2)
            .and_then(|layer| layer.text.as_ref())
            .expect("script text layer renders");
        assert_eq!(text.content, "1/60/1/0/1920/1");
    }

    #[test]
    fn typed_audio_plan_evaluates_plugin_parameters_and_drops_project_loader_metadata() {
        let input = json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Scene", "duration": 120}],
            "clips": [{
                "id": 7,
                "sceneId": 1,
                "type": "audio",
                "start": 10,
                "duration": 20,
                "layer": 0,
                "params": {},
                "audioPlugins": [{
                    "id": "CLAP:org.example.gain:0",
                    "enabled": true,
                    "params": {"0": 0.25, "1": true},
                    "keyframes": {"0": {
                        "start": {"frame": 0, "value": 0.25, "interp": "linear"},
                        "points": [{"frame": 10, "value": 0.75, "interp": "linear"}]
                    }},
                    "hostBackend": "truce-rack",
                    "nativeId": "org.example.gain",
                    "path": "/plugins/gain.clap"
                }],
                "effects": [{
                    "id": "audio",
                    "name": "Audio",
                    "enabled": true,
                    "params": {"path": "tone.wav"}
                }]
            }]
        });
        let bytes = serde_json::to_vec(&input).expect("serialize project fixture");
        let document = crate::project::parse_project_document(&bytes).expect("project parses");
        let mut plan = SceneRenderPlan::from_document(&document, 1).expect("scene plan builds");

        let frame = plan.evaluate(15);
        assert_eq!(frame.audio.len(), 1);
        assert_eq!(frame.audio[0].plugins.len(), 1);
        let plugin = &frame.audio[0].plugins[0];
        assert_eq!(plugin.id, "CLAP:org.example.gain:0");
        assert!(plugin.enabled);
        assert_eq!(plugin.params["0"], json!(0.5));
        assert_eq!(plugin.params["1"], json!(true));
        assert!(!plugin.extra.contains_key("hostBackend"));
        assert!(!plugin.extra.contains_key("nativeId"));
        assert!(!plugin.extra.contains_key("path"));
    }

    #[test]
    fn typed_frame_renders_counter_and_simple_shape_objects() {
        let input = serde_json::to_vec(&json!({
            "fps": 60.0,
            "clips": [{
                "id": 1,
                "layer": 0,
                "durationFrames": 120,
                "type": "counter",
                "effects": [{
                    "id": "counter",
                    "known": true,
                    "params": {
                        "mode": "value",
                        "startValue": 10,
                        "endValue": 110,
                        "digits": 4,
                        "decimals": 1,
                        "prefix": "[",
                        "suffix": "]",
                        "fontSize": 64,
                        "opacity": 0.5
                    }
                }]
            }, {
                "id": 2,
                "layer": 1,
                "durationFrames": 120,
                "type": "polygon_shape",
                "effects": [{
                    "id": "polygon_shape",
                    "known": true,
                    "params": {"sizeW": 320, "sizeH": 240, "sides": 6, "rotation": 15}
                }]
            }, {
                "id": 3,
                "layer": 2,
                "durationFrames": 120,
                "type": "pie_shape",
                "effects": [{
                    "id": "pie_shape",
                    "known": true,
                    "params": {"sizeW": 400, "sizeH": 300, "angle": 123.5}
                }]
            }]
        }))
        .expect("serialize custom-object fixture");
        let mut plan = BakePlan::parse(&input).expect("valid custom-object plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 30 });

        let counter = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 1)
            .and_then(|layer| layer.text.as_ref())
            .expect("counter produces a text render plan");
        assert_eq!(counter.content, "[0035.0]");
        assert_eq!(counter.font_size, 64.0);
        assert_eq!(counter.opacity, 0.5);
        assert!(counter.outline_enabled);

        let polygon = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 2)
            .and_then(|layer| layer.shape.as_ref())
            .expect("polygon object produces a shape render plan");
        assert_eq!(polygon.kind, ShapeKind::Polygon);
        assert_eq!(
            (polygon.width, polygon.height, polygon.sides),
            (320.0, 240.0, 6)
        );
        assert_eq!(polygon.rotation_degrees, 15.0);
        assert!(!polygon.normalize_vertices);
        assert!(!polygon.even_sides_half_step);
        assert_eq!(polygon.edge_padding, 4.0);

        let pie = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 3)
            .and_then(|layer| layer.shape.as_ref())
            .expect("pie object produces a shape render plan");
        assert_eq!(pie.kind, ShapeKind::Pie);
        assert_eq!(pie.sweep_degrees, 123.5);
        assert_eq!((pie.width, pie.height), (400.0, 300.0));
    }

    #[test]
    fn counter_modes_and_padding_match_the_qml_contract() {
        let mut params = BTreeMap::from([
            ("digits".to_owned(), json!(3)),
            ("decimals".to_owned(), json!(2)),
            ("prefix".to_owned(), json!("T=")),
            ("suffix".to_owned(), json!("s")),
            ("mode".to_owned(), json!("time")),
        ]);
        assert_eq!(counter_text(&params, 75, 120, 60.0), "T=001.25s");

        params.insert("mode".to_owned(), json!("frame"));
        params.insert("decimals".to_owned(), json!(0));
        assert_eq!(counter_text(&params, 7, 120, 60.0), "T=007s");

        params.insert("mode".to_owned(), json!("value"));
        params.insert("startValue".to_owned(), json!(-10));
        params.insert("endValue".to_owned(), json!(10));
        params.insert("digits".to_owned(), json!(2));
        assert_eq!(counter_text(&params, 30, 120, 60.0), "T=-05s");
    }

    #[test]
    fn typed_frame_renders_the_remaining_canvas_objects() {
        let clips = [
            (4, "track_line", json!({"lineWidth": 12, "arrow": false})),
            (5, "star", json!({"count": 25, "speed": 2, "seed": 9})),
            (
                6,
                "radial_lines",
                json!({"lineCount": 32, "spinSpeed": 0.5, "seed": 3}),
            ),
            (7, "flare", json!({"radius": 90, "ghosts": 0})),
            (8, "lens_flare_object", json!({"radius": 180, "ghosts": 4})),
        ]
        .into_iter()
        .map(|(id, clip_type, params)| {
            json!({
                "id": id,
                "layer": id,
                "durationFrames": 120,
                "type": clip_type,
                "effects": [{"id": clip_type, "known": true, "params": params}]
            })
        })
        .collect::<Vec<_>>();
        let input = serde_json::to_vec(&json!({"fps": 60.0, "clips": clips}))
            .expect("serialize Canvas-object fixture");
        let mut plan = BakePlan::parse(&input).expect("valid Canvas-object plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 10 });
        assert_eq!(frame.layers.len(), 5);

        let procedural = |clip_id| {
            frame
                .layers
                .iter()
                .find(|layer| layer.clip_id == clip_id)
                .and_then(|layer| layer.procedural.as_ref())
                .expect("clip produces a procedural render plan")
        };
        let ProceduralObjectRenderPlan::TrackLine(track) = procedural(4) else {
            panic!("track line plan kind");
        };
        assert_eq!(track.line_width, 12.0);
        assert!(!track.arrow);

        let ProceduralObjectRenderPlan::ParticleField(stars) = procedural(5) else {
            panic!("particle field plan kind");
        };
        assert_eq!((stars.count, stars.seed, stars.relative_frame), (25, 9, 10));

        let ProceduralObjectRenderPlan::RadialLines(lines) = procedural(6) else {
            panic!("radial lines plan kind");
        };
        assert_eq!(
            (lines.line_count, lines.seed, lines.relative_frame),
            (32, 3, 10)
        );

        let ProceduralObjectRenderPlan::LensFlare(flare) = procedural(7) else {
            panic!("flare plan kind");
        };
        assert_eq!((flare.radius, flare.ghosts), (90.0, 0));

        let ProceduralObjectRenderPlan::LensFlare(lens_flare) = procedural(8) else {
            panic!("lens flare plan kind");
        };
        assert_eq!((lens_flare.radius, lens_flare.ghosts), (180.0, 4));
    }

    #[test]
    fn legacy_nested_script_checks_match_imported_flags() {
        let values = serde_json::json!({"check0":"100", "check1":"0", "check2":"bad", "check3":-1});
        assert_eq!(
            super::script_check_values(Some(&values)),
            [
                ("check0".to_owned(), true),
                ("check1".to_owned(), false),
                ("check3".to_owned(), true)
            ]
        );
    }

    #[test]
    fn keyframed_checks_override_nested_values_in_both_script_kinds() {
        let effect = |id: &str| {
            json!({
                "id":id, "known":true,
                "params":{"scriptBody":"obj.ox = obj.check0 and 8 or 3", "check0":true,
                          "exoChecks":{"check0":"1"}},
                "keyframes":{"check0":[
                    {"frame":0,"value":false,"interp":"linear"},
                    {"frame":10,"value":true,"interp":"linear"},
                    {"frame":20,"value":false}
                ]}
            })
        };
        let input = serde_json::to_vec(&json!({"fps":30.0, "clips":[{
            "id":1, "type":"aviutl_script", "durationFrames":30,
            "effects":[effect("aviutl_script"), effect("aviutl_anm_script")]
        }]}))
        .unwrap();
        let mut plan = BakePlan::parse(&input).unwrap();
        for (current_frame, checked, offset) in [
            (0, false, 3.0),
            (9, false, 3.0),
            (10, true, 8.0),
            (11, true, 8.0),
            (20, false, 3.0),
        ] {
            let frame = plan.compute_frame(EvaluationKey { current_frame });
            let layer = &frame.layers[0];
            let script = layer.script.as_ref().unwrap();
            assert_eq!(script.checks, [("check0".to_owned(), checked)]);
            assert_eq!(layer.transform.x, offset);
        }
    }

    #[test]
    fn custom_plan_uses_the_first_runnable_effect() {
        for enabled in [false, true] {
            let input = serde_json::to_vec(&json!({"fps":30.0, "clips":[{
                "id":1, "durationFrames":30, "type":"aviutl_script", "effects":[
                    {"id":"aviutl_script", "known":true},
                    {"id":"aviutl_script", "known":true,"params":{"scriptBody":""}},
                    {"id":"aviutl_script", "known":true,"enabled":enabled,
                        "params":{"scriptBody":"obj.ox=3", "track0":4}}
                ]
            }]}))
            .unwrap();
            let mut plan = BakePlan::parse(&input).unwrap();
            let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
            let script = frame.layers[0].script.as_ref();
            assert_eq!(script.is_some(), enabled);
            if let Some(script) = script {
                assert_eq!(script.body, "obj.ox=3");
                assert_eq!(script.tracks, [("track0".to_owned(), 4.0)]);
            }
        }
    }

    #[test]
    fn script_clips_carry_their_body_params_and_frame_timing() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "width": 640,
            "height": 360,
            "clips": [{
                "id": 7,
                "layer": 3,
                "startFrame": 0,
                "durationFrames": 60,
                "type": "aviutl_script",
                "effects": [{
                    "id": "aviutl_script",
                    "known": true,
                    "params": {
                        "scriptBody": "obj.load(\"figure\",\"円\",0xffffff,50)",
                        "exoScript": "设定@uf_circle",
                        "exoTracks": {"track0": 8.0, "track1": "2.5"},
                        "exoChecks": {"check0": "1"},
                        "exoScriptParameter": "mode=fast",
                        "scriptModuleDir": "/tmp/scripts",
                        "scriptModuleRoot": "/tmp",
                        "scriptModuleCodePage": 932
                    }
                }]
            }]
        }))
        .expect("serialize script-object fixture");
        let mut plan = BakePlan::parse(&input).expect("valid script-object plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 10 });
        let layer = frame.layers.first().expect("clip is active");
        let script = layer.script.as_ref().expect("script plan present");
        assert_eq!(script.body, "obj.load(\"figure\",\"円\",0xffffff,50)");
        assert_eq!(script.script_name, "设定@uf_circle");
        assert_eq!(
            script.tracks,
            [("track0".to_owned(), 8.0), ("track1".to_owned(), 2.5)]
        );
        assert_eq!(script.checks, [("check0".to_owned(), true)]);
        assert_eq!(script.param.as_deref(), Some("mode=fast"));
        assert_eq!(script.module_dir.as_deref(), Some("/tmp/scripts"));
        assert_eq!(script.module_root.as_deref(), Some("/tmp"));
        assert_eq!(script.module_code_page, Some(932));
        assert_eq!((script.frame, script.totalframe), (10, 60));
        // obj.layer is the 1-based UI layer (the document layer is 0-based here).
        assert_eq!(
            (script.screen, script.layer, script.object_id),
            ((640, 360), 4, 7)
        );
        // The plan is evaluatable end to end: the body loads a figure, which the
        // end-of-script draw picks up.
        let output = script
            .evaluate(&crate::exo::ScriptDrawBudget::default())
            .expect("script evaluates");
        assert_eq!(output.draws.len(), 1);
    }

    #[test]
    fn script_track_modes_follow_edits_instead_of_stale_raw_ranges() {
        let mut effect = CachedEffect::default();
        effect.params.insert(
            "exoTracks".into(),
            json!({"track0":"0,2,5", "track1":"0,2,5", "track2":"3,3,37"}),
        );
        let points = json!([{"frame":0,"value":0,"interp":"none"},{"frame":4,"value":1,"interp":"random"},{"frame":8,"value":2}]);
        effect.tracks.insert(
            "track0".into(),
            ResolvedTrack::from_document_track(&points, json!(0), 9),
        );
        let sampled = json!([{"frame":0,"value":0},{"frame":8,"value":2,"options":{"exoMotion":"31@curve@file"}}]);
        effect.tracks.insert(
            "track3".into(),
            ResolvedTrack::from_document_track(&sampled, json!(0), 9),
        );
        assert_eq!(script_track_modes(&effect, 3), [3, 0, 5, 15]);
        assert_eq!(script_track_modes(&effect, 4), [6, 0, 5, 15]);
        assert_eq!(script_track_modes(&effect, 8), [6, 0, 5, 15]);
    }

    #[test]
    fn script_names_follow_exedit_positions_even_after_an_animation_inserts_passes() {
        let input = serde_json::to_vec(&json!({
            "fps":30,"width":640,"height":360,
            "clips":[{"id":1,"layer":1,"type":"aviutl_script","startFrame":0,"durationFrames":60,
                "effects":[
                    {"id":"transform","known":true},
                    {"id":"aviutl_anm_script","known":true,"params":{"exoScript":"first","scriptBody":"assert(getoption('script_name',-1)=='dot'); effect('Invert','flipY',true); obj.ox=1"}},
                    {"id":"aviutl_anm_script","known":true,"enabled":false,"params":{"exoScript":"off","scriptBody":"obj.ox=50"}},
                    {"id":"aviutl_anm_script","known":true,"params":{"exoScript":"last","scriptBody":"local n=function(i,s) return getoption('script_name',i,s) end; assert(n(-1)=='off' and n(-1,true)=='first' and n(-2,true)=='dot' and n(1,true)=='' and n(2)=='tail' and n(3)==''); obj.ox=4"}},
                    {"id":"blur","known":true},
                    {"id":"aviutl_anm_script","known":true,"params":{"exoScript":"tail"}},
                    {"id":"aviutl_script","known":true,"params":{"exoScript":"dot","scriptBody":"assert(getoption('script_name',1)=='first' and getoption('script_name',2,false)=='off' and getoption('script_name',2,true)=='last'); obj.oy=3"}}
                ]}]
        })).unwrap();
        let mut plan = BakePlan::parse(&input).unwrap();
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        let layer = &frame.layers[0];
        assert_eq!(layer.transform.x, 5.0);
        assert_eq!(
            layer
                .script
                .as_ref()
                .unwrap()
                .evaluate(&Default::default())
                .unwrap()
                .transform
                .oy,
            3.0
        );
    }

    #[test]
    fn animation_scripts_mutate_the_layer_transform_in_exedit_units() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "width": 640,
            "height": 360,
            "clips": [{
                "id": 1,
                "layer": 1,
                "startFrame": 0,
                "durationFrames": 60,
                "type": "video",
                "effects": [{
                    "id": "transform",
                    "known": true,
                    "params": {"x": 100, "y": 20, "scale": 200, "opacity": 0.8}
                }, {
                    "id": "aviutl_anm_script",
                    "known": true,
                    "params": {
                        "scriptBody": "obj.ox = 30; obj.rz = 45; obj.zoom = 0.5; obj.alpha = 0.5; obj.cx = 1e100; obj.cy = 2; obj.cz = 3; obj.aspect = 0.5",
                        "exoTracks": {"track0": "10"}
                    }
                }]
            }]
        }))
        .expect("serialize animation-script fixture");
        let mut plan = BakePlan::parse(&input).expect("valid animation-script plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 5 });
        let layer = frame.layers.first().expect("clip is active");
        // Offsets add, zoom and alpha multiply, in the units obj documents.
        assert!((layer.transform.x - 130.0).abs() < 1e-6);
        assert!((layer.transform.rotation_z - 45.0).abs() < 1e-6);
        assert!((layer.transform.scale_percent - 100.0).abs() < 1e-6);
        assert!((layer.transform.opacity - 0.4).abs() < 1e-6);
        let t = layer.transform;
        assert_eq!(
            (t.pivot_x, t.pivot_y, t.pivot_z, t.aspect),
            (0.0, 0.0, 0.0, 0.0)
        );
    }

    #[test]
    fn chained_animation_scripts_accumulate_offsets_from_the_same_base() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "width": 640,
            "height": 360,
            "clips": [{
                "id": 1,
                "layer": 1,
                "startFrame": 0,
                "durationFrames": 60,
                "type": "video",
                "effects": [{
                    "id": "aviutl_anm_script",
                    "known": true,
                    "params": {
                        "scriptBody": "obj.ox = obj.getvalue(\"x\") + 10",
                        "exoTracks": {}
                    }
                }, {
                    "id": "aviutl_anm_script",
                    "known": true,
                    "params": {
                        "scriptBody": "obj.ox = obj.getvalue(\"x\") + 5",
                        "exoTracks": {}
                    }
                }]
            }]
        }))
        .expect("serialize chained animation-script fixture");
        let mut plan = BakePlan::parse(&input).expect("valid chained plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        let layer = frame.layers.first().expect("clip is active");
        // Both read the original X of zero; their offsets add.
        assert!((layer.transform.x - 15.0).abs() < 1e-6);
    }

    #[test]
    fn scripts_read_other_layers_at_the_requested_frame_without_running_them() {
        let input = serde_json::to_vec(&json!({
            "fps": 10.0,
            "width": 640,
            "height": 360,
            "clips": [
                {"id": 1, "layer": 0, "startFrame": 0, "durationFrames": 20,
                 "type": "aviutl_script", "effects": [
                    {"id": "transform", "known": true, "params": {"x": 0}},
                    {"id":"aviutl_anm_script", "known":true,"params":{"scriptBody":"obj.ox=getvalue('layer2.x'); obj.oy=getvalue('layer2.y',0.8)"}},
                    {"id": "aviutl_script", "known": true, "params": {
                        "scriptBody": "assert(getvalue('layer2.x') == 20 and getvalue('layer2.x',0) == 0 and getvalue('layer2.x',-3) == nil); assert(getvalue('layer2.x',1.5)==70 and getvalue('layer2.x',2)==nil and getvalue('layer1.x')==0); obj.ox = getvalue('layer2.x')"
                    }}]},
                {"id": 2, "layer": 1, "startFrame": 0, "durationFrames": 15,
                 "type": "video", "effects": [
                    {"id":"aviutl_anm_script", "known":true,"params":{"scriptBody":"obj.ox=100"}},
                    {"id": "transform", "known": true,
                     "params": {"x": 0,"y":"=time*10"},
                     "keyframes": {"x": [{"frame": 0, "value": 0}, {"frame": 10, "value": 20}]}}
                 ]},
                {"id":3,"layer":1,"startFrame":15,"durationFrames":5,"type":"rect","effects":[{"id":"transform","known":true,"params":{"x":70}}]}
            ]
        })).unwrap();
        let mut plan = BakePlan::parse(&input).unwrap();
        let frame = plan.compute_frame(EvaluationKey { current_frame: 10 });
        let source = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 1)
            .expect("script source");
        assert_eq!((source.transform.x, source.transform.y), (20.0, 8.0));
        let output = source
            .script
            .as_ref()
            .expect("script plan")
            .evaluate(&Default::default())
            .expect("layer query evaluates");
        assert_eq!(output.transform.ox, 20.0);
    }

    #[test]
    fn script_sections_use_clip_midpoints_not_parameter_keyframes() {
        let input = json!({
            "version":3, "settings":{"width":640,"height":360,"fps":10,"sampleRate":48000},
            "scenes":[{"id":1,"duration":45,"fps":10}],
            "clips":[{"id":1,"sceneId":1,"type":"aviutl_script","start":5,"duration":21,"layer":0,
                "midpoints":[14,0,5,14,-1,21],
                "effects":[
                    {"id":"transform","params":{"x":0},"keyframes":{"x":{"start":{"frame":0,"value":0},"points":[{"frame":10,"value":100},{"frame":20,"value":200}]}}},
                    {"id":"aviutl_anm_script","params":{"scriptBody":"obj.oy=getvalue('x',-0.1,2)"}},
                    {"id":"aviutl_script","params":{"track0":0,"scriptBody":r#"
                        obj.framerate=100; obj.totalframe=999
                        assert(getoption('section_num')==3)
                        assert(getvalue('time',0,0)==0 and getvalue('time',0,1)==0.5)
                        assert(getvalue('time',0,2)==1.4 and getvalue('time',0,3)==2)
                        assert(getvalue('time',0,-1)==2 and getvalue('time',0,100)==2)
                        assert(getvalue('x',0,1)==50 and getvalue('layer1.x',0.1,2)==150)
                        obj.ox=getvalue(0,0.1,1)
                    "#},"keyframes":{"track0":{"start":{"frame":0,"value":0},"points":[{"frame":20,"value":40}]}}}
                ]}]
        });
        let mut doc =
            crate::project::parse_project_document(&serde_json::to_vec(&input).unwrap()).unwrap();
        let mut plan = SceneRenderPlan::from_document(&doc, 1).unwrap();
        let frame = plan.evaluate(11);
        let layer = &frame.layers[0];
        assert_eq!(layer.transform.y, 130.0);
        let script = layer.script.as_ref().unwrap();
        assert_eq!(
            script.evaluate(&Default::default()).unwrap().transform.ox,
            12.0
        );
        // Changing only the object's section markers changes the deferred plan.
        doc.clips[0]
            .extra
            .insert("midpoints".into(), json!([5, 15]));
        let mut edited = SceneRenderPlan::from_document(&doc, 1).unwrap();
        let next = edited.evaluate(11);
        assert_eq!(next.layers[0].transform.y, 140.0);
        assert_ne!(
            script.options,
            next.layers[0].script.as_ref().unwrap().options
        );
    }

    #[test]
    fn timed_script_tracks_are_local_to_each_filter_and_sample_from_the_inclusive_end() {
        let input=serde_json::to_vec(&json!({"fps":10,"width":640,"height":360,
            "clips":[{"id":1,"startFrame":5,"durationFrames":11,"type":"aviutl_script","effects":[
                {"id":"transform","known":true,"params":{"x":0},"keyframes":{"x":[{"frame":0,"value":0},{"frame":10,"value":100}]}},
                {"id":"aviutl_anm_script","known":true,"params":{"track0":5,"scriptBody":"assert(getvalue('x',0,-1)==100 and getvalue(0)==9); obj.oy=getvalue(0,-0.2,-1)"},
                 "keyframes":{"track0":[{"frame":0,"value":5},{"frame":10,"value":15}]}},
                {"id":"aviutl_anm_script","known":true,"params":{"track0":7,"scriptBody":"obj.oy=getvalue(0,0.8)"}},
                {"id":"aviutl_script","known":true,"params":{"track0":10,"track1":"=time*20","scriptBody":"assert(getvalue('track.track0',0.9)==10 and getvalue('0',0,-1)==30); assert(getvalue(1,0.5,0)==10 and getvalue(1,-0.2,-1)==16); obj.ox=getvalue('x',-0.5,-1)"},
                 "keyframes":{"track0":[{"frame":0,"value":10,"interp":"none"},{"frame":10,"value":30}]}}
            ]}]})).unwrap();
        let mut plan = BakePlan::parse(&input).unwrap();
        let frame = plan.compute_frame(EvaluationKey { current_frame: 9 });
        let layer = &frame.layers[0];
        assert_eq!(layer.transform.y, 20.0);
        assert_eq!(
            layer
                .script
                .as_ref()
                .unwrap()
                .evaluate(&Default::default())
                .unwrap()
                .transform
                .ox,
            50.0
        );
    }

    #[test]
    fn timed_script_queries_use_the_same_active_track_as_the_layer() {
        for (enabled, interpolation, expected) in [
            (false, "linear", 0.0),
            (true, "none", 0.0),
            (true, "linear", 50.0),
        ] {
            let input = serde_json::to_vec(&json!({
                "fps":30.0, "width":640, "height":360,
                "clips":[{"id":1, "layer":0, "durationFrames":60, "type":"aviutl_script", "effects":[
                    {"id":"transform", "known":true, "enabled":enabled, "params":{"x":0},
                     "keyframes":{"x":[{"frame":0,"value":0,"interp":interpolation},{"frame":30,"value":100}]}},
                    {"id":"aviutl_anm_script", "known":true, "params":{"scriptBody":"obj.oy = obj.getvalue('x',0.5)"}},
                    {"id":"aviutl_script", "known":true, "params":{"scriptBody":"assert(obj.layer == 1); obj.ox = obj.getvalue('x',0.5)"}}
                ]}]
            })).unwrap();
            let mut plan = BakePlan::parse(&input).unwrap();
            let frame = plan.compute_frame(EvaluationKey { current_frame: 15 });
            let layer = &frame.layers[0];
            assert_eq!(layer.transform.x, expected);
            assert_eq!(layer.transform.y, expected);
            let result = layer
                .script
                .as_ref()
                .unwrap()
                .evaluate(&Default::default())
                .unwrap();
            assert_eq!(result.transform.ox, f64::from(expected));
        }
    }

    #[test]
    fn custom_scripts_read_standard_drawing_before_layer_offsets_and_animation() {
        let input = serde_json::to_vec(&json!({
            "fps":30.0, "layerSettings":[{"layer":1,"x":20}],
            "clips":[{"id":1,"layer":1,"durationFrames":60,"type":"aviutl_script","effects":[
                {"id":"transform","known":true,"params":{"x":10,"y":"12","aspect":"=2"},
                 "expressions":{"y":"missing + 1"},"keyframes":{"x":[{"frame":0,"value":10}]}},
                {"id":"aviutl_anm_script","known":true,"params":{"scriptBody":"obj.oy=5"}},
                {"id":"aviutl_script","known":true,"params":{"scriptBody":"assert(getvalue('x')==10 and getvalue('x',obj.time)==10 and getvalue('y')==12 and getvalue('y',obj.time)==12 and getvalue('aspect')==1 and getvalue('aspect',obj.time)==1)"}}
            ]}]
        })).unwrap();
        let mut plan = BakePlan::parse(&input).unwrap();
        let frame = plan.compute_frame(EvaluationKey { current_frame: 15 });
        let layer = &frame.layers[0];
        assert_eq!((layer.transform.x, layer.transform.y), (30.0, 17.0));
        layer
            .script
            .as_ref()
            .unwrap()
            .evaluate(&Default::default())
            .unwrap();
    }

    #[test]
    fn timed_clocks_follow_clip_bounds_and_aspect_tracks_are_clamped() {
        let input = serde_json::to_vec(&json!({"fps":30.0,"clips":[{
            "id":1,"durationFrames":60,"type":"aviutl_script","effects":[
                {"id":"transform","known":true,"params":{"x":"=time*10","aspect":0},
                 "keyframes":{"x":[{"frame":10,"value":0},{"frame":30,"value":5}],
                    "aspect":[{"frame":0,"value":-2},{"frame":15,"value":0.5},{"frame":30,"value":2}]}},
                {"id":"aviutl_script","known":true,"params":{"scriptBody":"assert(getvalue('x',1.5)==15 and getvalue('x',0)==0 and getvalue('aspect',0)==-1 and getvalue('aspect',0.5)==0.5 and getvalue('aspect',1.5)==1)"}}
            ]
        }]})).unwrap();
        let mut plan = BakePlan::parse(&input).unwrap();
        let frame = plan.compute_frame(EvaluationKey { current_frame: 45 });
        let script = frame.layers[0].script.as_ref().unwrap();
        assert_eq!(frame.layers[0].transform.x, 15.0);
        let base = script.base.as_ref().unwrap();
        assert_eq!(base.value_at("x", 1e308), Some(59.0 / 30.0 * 10.0));
        assert_eq!(base.value_at("aspect", -1e308), Some(-1.0));
        script.evaluate(&Default::default()).unwrap();
    }

    #[test]
    fn timed_reads_debit_nested_vm_work_but_reuse_the_same_sample() {
        use crate::exo::{ScriptDrawBudget, ScriptDrawError};
        let input = serde_json::to_vec(&json!({"fps":30.0,"clips":[{
            "id":1,"durationFrames":60,"type":"aviutl_script","effects":[
                {"id":"transform","known":true,"params":{"x":"=y+1",
                 "y":"=(function() local a=0; for i=1,5000 do a=a+1 end; return a end)()"}},
                {"id":"aviutl_script","known":true,"params":{"scriptBody":"assert(getvalue('x',0)==5001)"}}
            ]
        }]})).unwrap();
        let mut plan = BakePlan::parse(&input).unwrap();
        let mut frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        let script = frame.layers[0].script.as_mut().unwrap();
        let small = ScriptDrawBudget::new(6000);
        assert_eq!(
            script.evaluate(&small).unwrap_err(),
            ScriptDrawError::Budget
        );
        script.body = "return".into();
        assert_eq!(
            script.evaluate(&small).unwrap_err(),
            ScriptDrawError::Budget
        );
        let budget = ScriptDrawBudget::new(100_000);
        script.body = "for i=1,100 do assert(getvalue('x',0)==5001) end".into();
        script.evaluate(&budget).unwrap();
        script.body = "for i=1,15 do getvalue('x',i/30) end".into();
        assert_eq!(
            script.evaluate(&budget).unwrap_err(),
            ScriptDrawError::Budget
        );
    }

    #[test]
    fn timed_queries_apply_expressions_at_the_requested_frame() {
        let input = serde_json::to_vec(&json!({
            "fps":30.0, "clips":[{"id":1, "layer":0, "startFrame":5, "durationFrames":60,
            "type":"aviutl_script", "effects":[
                {"id":"transform", "known":true, "params":{"x":"=value+2", "z":"=time*10", "cx":3, "cy":"=missing+1", "cz":"=above.x"},
                 "expressions":{"cx":"x+value"},
                 "keyframes":{"x":[{"frame":0,"value":0,"interp":"linear"},{"frame":30,"value":100}],
                  "cy":[{"frame":0,"value":7}]}},
                {"id":"aviutl_anm_script", "known":true, "params":{"scriptBody":"obj.oy = obj.getvalue('x',0.5)"}},
                {"id":"aviutl_script", "known":true, "params":{"scriptBody":"assert(getvalue('x',0.5)==52 and getvalue('cx',0.5)==55 and getvalue('z',0.5)==5 and getvalue('cy',0.5)==7 and getvalue('cz',0.5)==12)"}}
            ]}, {"id":2,"layer":1,"startFrame":19,"durationFrames":2,"type":"text",
            "effects":[{"id":"transform","known":true,"params":{"x":12}}]}]
        })).unwrap();
        let mut plan = BakePlan::parse(&input).unwrap();
        for current_frame in [5, 20, 35] {
            let frame = plan.compute_frame(EvaluationKey { current_frame });
            let layer = &frame.layers[0];
            assert_eq!(layer.transform.y, 52.0);
            if current_frame == 20 {
                assert_eq!(layer.transform.x, 52.0);
            }
            layer
                .script
                .as_ref()
                .unwrap()
                .evaluate(&Default::default())
                .unwrap();
        }
    }

    #[test]
    fn a_collapsed_entrance_can_have_an_undefined_axis_ratio() {
        let base = EvaluatedTransform::default();
        let mut output = crate::exo::ScriptDrawOutput::default();
        output.transform.zoom = 0.0;
        output.transform.aspect = f64::NAN;
        assert_eq!(base.with_script_animation(&output).scale_percent, 0.0);
        output.transform.aspect = f64::INFINITY;
        assert_eq!(base.with_script_animation(&output), base);
        output.transform.aspect = f64::NAN;
        output.transform.cx = f64::NAN;
        assert_eq!(base.with_script_animation(&output), base);
    }

    #[test]
    fn an_animation_script_that_draws_or_fails_leaves_the_transform_alone() {
        for body in [
            "obj.ox = 12; obj.load('figure','円',0xffffff,10)",
            "obj.ox = 12; obj.getvalue('pos')",
            "obj.ox = 12; obj.ry = 1e100",
            "obj.ox = 12; obj.zoom = 0/0",
            "obj.ox = 12; obj.alpha = 1/0",
            "obj.ox = 12; obj.cx = 0/0",
            "obj.ox = 12; obj.cy = 1/0",
            "obj.ox = 12; obj.cz = -1/0",
            "obj.ox = 12; obj.aspect = 0/0",
        ] {
            let input = serde_json::to_vec(&json!({
                "fps": 30.0,
                "width": 640,
                "height": 360,
                "clips": [{
                    "id": 1,
                    "layer": 1,
                    "startFrame": 0,
                    "durationFrames": 60,
                    "type": "video",
                    "effects": [{
                        "id": "transform",
                        "known": true,
                        "params": {"x": 100}
                    }, {
                        "id": "aviutl_anm_script",
                        "known": true,
                        "params": {"scriptBody": body, "exoTracks": {}}
                    }]
                }]
            }))
            .expect("serialize animation-script fixture");
            let mut plan = BakePlan::parse(&input).expect("valid plan");
            let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
            let layer = frame.layers.first().expect("clip is active");
            assert!(
                (layer.transform.x - 100.0).abs() < 1e-6,
                "{body} changed the transform"
            );
        }
    }

    #[test]
    fn group_controls_apply_to_the_same_following_layer_range_as_qml() {
        let input = serde_json::to_vec(&json!({
            "fps": 60.0,
            "clips": [{
                "id": 1,
                "layer": 1,
                "durationFrames": 120,
                "type": "GroupControl",
                "effects": [{
                    "id": "GroupControl",
                    "known": true,
                    "params": {
                        "layerCount": 1,
                        "x": 100,
                        "y": 20,
                        "z": 5,
                        "scale": 200,
                        "rotationZ": 90,
                        "opacity": 0.5
                    }
                }]
            }, {
                "id": 2,
                "layer": 2,
                "durationFrames": 120,
                "type": "rect",
                "effects": [{
                    "id": "transform",
                    "known": true,
                    "params": {"x": 10, "y": 0, "z": 2, "rotationZ": 5, "opacity": 0.8}
                }, {
                    "id": "rect",
                    "known": true,
                    "params": {"sizeW": 20, "sizeH": 20}
                }]
            }, {
                "id": 3,
                "layer": 3,
                "durationFrames": 120,
                "type": "rect",
                "effects": [{
                    "id": "transform",
                    "known": true,
                    "params": {"x": 10, "opacity": 0.8}
                }, {
                    "id": "rect",
                    "known": true,
                    "params": {"sizeW": 20, "sizeH": 20}
                }]
            }]
        }))
        .expect("serialize group-control fixture");
        let mut plan = BakePlan::parse(&input).expect("valid group-control plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        let controlled = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 2)
            .expect("controlled layer");
        assert!((controlled.transform.x - 100.0).abs() < 0.001);
        assert!((controlled.transform.y - 40.0).abs() < 0.001);
        assert!((controlled.transform.z - 9.0).abs() < 0.001);
        assert_eq!(controlled.transform.rotation_z, 95.0);
        assert!((controlled.transform.opacity - 0.4).abs() < 0.001);
        assert!((controlled.transform.scale_percent - 200.0).abs() < 0.001);

        let outside_range = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 3)
            .expect("outside layer");
        assert_eq!(outside_range.transform.x, 10.0);
        assert_eq!(outside_range.transform.rotation_z, 0.0);
        assert!((outside_range.transform.opacity - 0.8).abs() < 0.001);
    }

    #[test]
    fn exo_zoom_re_encodes_the_two_axes_as_scale_and_aspect() {
        let mut wide = EvaluatedTransform {
            scale_percent: 100.0,
            ..Default::default()
        };
        scale_transform_xy(&mut wide, 1.2, 1.0);
        assert!((wide.scale_percent - 100.0).abs() < 1e-4);
        assert!((wide.aspect - 0.2).abs() < 1e-4);

        let mut tall = EvaluatedTransform {
            scale_percent: 100.0,
            ..Default::default()
        };
        scale_transform_xy(&mut tall, 1.0, 1.2);
        assert!((tall.scale_percent - 100.0).abs() < 1e-4);
        assert!((tall.aspect + 0.2).abs() < 1e-4);
    }

    #[test]
    fn group_control_filters_are_applied_to_each_covered_layer() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "width": 640,
            "height": 360,
            "clips": [{
                "id": 1,
                "layer": 1,
                "durationFrames": 30,
                "type": "GroupControl",
                "effects": [{
                    "id": "aviutl_anm_script",
                    "known": true,
                    "params": {"scriptBody": "obj.ox = 30"}
                }, {
                    "id": "exo_color_shift",
                    "known": true,
                    "params": {"width": 10, "angle": 0, "strength": 100, "shiftType": 0}
                }, {
                    "id": "exo_rotation",
                    "known": true,
                    "params": {"rotationZ": 30}
                }, {
                    "id": "GroupControl",
                    "known": true,
                    "params": {"layerCount": 1}
                }]
            }, {
                "id": 2,
                "layer": 2,
                "durationFrames": 30,
                "type": "rect",
                "effects": [{
                    "id": "transform",
                    "known": true,
                    "params": {"x": 10}
                }, {
                    "id": "rect",
                    "known": true,
                    "params": {"sizeW": 20, "sizeH": 20}
                }]
            }, {
                "id": 3,
                "layer": 3,
                "durationFrames": 30,
                "type": "rect",
                "effects": [{
                    "id": "transform",
                    "known": true,
                    "params": {"x": 10}
                }, {
                    "id": "rect",
                    "known": true,
                    "params": {"sizeW": 20, "sizeH": 20}
                }]
            }]
        }))
        .expect("serialize group-filter fixture");
        let mut plan = BakePlan::parse(&input).expect("valid group-filter plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        let controlled = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 2)
            .expect("controlled layer");
        assert!((controlled.transform.x - 40.0).abs() < 1e-6);
        assert!((controlled.transform.rotation_z - 30.0).abs() < 1e-6);
        assert!(
            controlled
                .effects
                .iter()
                .any(|effect| effect.id == "exo_color_shift" && effect.group_source.is_some())
        );
        let outside = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 3)
            .expect("outside layer");
        assert_eq!(outside.transform.x, 10.0);
        assert!(
            outside
                .effects
                .iter()
                .all(|effect| effect.id != "exo_color_shift")
        );
    }

    #[test]
    fn a_group_control_can_block_group_controls_above_it() {
        for (inherits, expected_x) in [(false, 10.0), (true, 110.0)] {
            let input = serde_json::to_vec(&json!({
                "fps": 30.0,
                "clips": [{
                    "id": 1, "layer": 1, "durationFrames": 30, "type": "GroupControl",
                    "effects": [{"id": "GroupControl", "known": true, "params": {
                        "layerCount": 2, "x": 100, "inheritsUpper": true
                    }}]
                }, {
                    "id": 2, "layer": 2, "durationFrames": 30, "type": "GroupControl",
                    "effects": [{"id": "GroupControl", "known": true, "params": {
                        "layerCount": 1, "x": 0, "inheritsUpper": inherits
                    }}]
                }, {
                    "id": 3, "layer": 3, "durationFrames": 30, "type": "rect",
                    "effects": [{"id": "transform", "known": true, "params": {"x": 10}},
                        {"id": "rect", "known": true, "params": {"sizeW": 20, "sizeH": 20}}]
                }]
            }))
            .expect("serialize inheritance fixture");
            let mut plan = BakePlan::parse(&input).expect("valid inheritance plan");
            let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
            let layer = frame
                .layers
                .iter()
                .find(|layer| layer.clip_id == 3)
                .unwrap();
            assert!(
                (layer.transform.x - expected_x).abs() < 1e-6,
                "inherits {inherits}"
            );
        }
    }

    #[test]
    fn same_group_controls_only_target_the_same_group() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "clips": [{
                "id": 1, "layer": 1, "durationFrames": 30, "type": "GroupControl",
                "group": 5,
                "effects": [{"id": "GroupControl", "known": true, "params": {
                    "layerCount": 1, "x": 100, "inheritsUpper": true, "sameGroupOnly": true
                }}]
            }, {
                "id": 2, "layer": 2, "durationFrames": 30, "type": "rect", "group": 5,
                "effects": [{"id": "transform", "known": true, "params": {"x": 10}},
                    {"id": "rect", "known": true, "params": {"sizeW": 20, "sizeH": 20}}]
            }, {
                "id": 3, "layer": 2, "durationFrames": 30, "type": "rect", "group": 6,
                "effects": [{"id": "transform", "known": true, "params": {"x": 10}},
                    {"id": "rect", "known": true, "params": {"sizeW": 20, "sizeH": 20}}]
            }, {
                "id": 4, "layer": 2, "durationFrames": 30, "type": "rect",
                "effects": [{"id": "transform", "known": true, "params": {"x": 10}},
                    {"id": "rect", "known": true, "params": {"sizeW": 20, "sizeH": 20}}]
            }]
        }))
        .expect("serialize group fixture");
        let mut plan = BakePlan::parse(&input).expect("valid group plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        let x = |id| {
            frame
                .layers
                .iter()
                .find(|layer| layer.clip_id == id)
                .unwrap()
                .transform
                .x
        };
        assert!((x(2) - 110.0).abs() < 1e-6, "same group is controlled");
        assert_eq!(x(3), 10.0, "another group is not controlled");
        assert_eq!(x(4), 10.0, "ungrouped objects are not controlled");
    }

    #[test]
    fn exo_rotation_applies_without_any_transform_effect() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "clips": [{
                "id": 1, "layer": 0, "durationFrames": 30, "type": "rect",
                "effects": [
                    {"id": "exo_rotation", "known": true, "params": {"rotationZ": 90}},
                    {"id": "rect", "known": true, "params": {"sizeW": 20, "sizeH": 20}}
                ]
            }]
        }))
        .expect("serialize rotation-only fixture");
        let mut plan = BakePlan::parse(&input).expect("valid rotation-only plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        assert!((frame.layers[0].transform.rotation_z - 90.0).abs() < 1e-6);
    }

    #[test]
    fn inherited_effect_indices_clear_disabled_original_indices() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "width": 640,
            "height": 360,
            "clips": [{
                "id": 1, "layer": 1, "durationFrames": 30, "type": "GroupControl",
                "effects": [
                    {"id": "aviutl_anm_script", "known": true,
                     "params": {"scriptBody": "obj.ox = 30"}},
                    {"id": "GroupControl", "known": true, "params": {"layerCount": 1}}
                ]
            }, {
                "id": 2, "layer": 2, "durationFrames": 30, "type": "rect",
                "effects": [
                    {"id": "transform", "known": true, "enabled": false,
                     "params": {"x": 10}},
                    {"id": "rect", "known": true, "params": {"sizeW": 20, "sizeH": 20}},
                    {"id": "monochrome", "known": true, "params": {"strength": 100}}
                ]
            }]
        }))
        .expect("serialize index fixture");
        let mut plan = BakePlan::parse(&input).expect("valid index plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        let layer = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 2)
            .unwrap();
        let indices: Vec<usize> = layer
            .effects
            .iter()
            .map(|effect| effect.effect_index)
            .collect();
        assert_eq!(indices, [1, 2, 3]);
        assert!(layer.effects.iter().any(|effect| effect.id == "monochrome"));
        assert!(
            layer
                .effects
                .iter()
                .any(|effect| effect.id == "aviutl_anm_script" && effect.group_source.is_some())
        );
    }

    #[test]
    fn inherited_track_queries_use_the_control_relative_clock() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "width": 640,
            "height": 360,
            "clips": [{
                "id": 1, "layer": 1, "startFrame": 0, "durationFrames": 90,
                "type": "GroupControl",
                "effects": [
                    {"id": "aviutl_anm_script", "known": true,
                     "params": {
                         "track0": 10,
                         "scriptBody": "obj.ox = obj.getvalue('track.track0', obj.time)"
                     },
                     "keyframes": {"track0": [
                         {"frame": 0, "value": 10},
                         {"frame": 90, "value": 100}
                     ]}},
                    {"id": "GroupControl", "known": true, "params": {"layerCount": 1}}
                ]
            }, {
                "id": 2, "layer": 2, "startFrame": 30, "durationFrames": 60,
                "type": "rect",
                "effects": [
                    {"id": "transform", "known": true, "params": {}},
                    {"id": "rect", "known": true, "params": {"sizeW": 20, "sizeH": 20}}
                ]
            }]
        }))
        .expect("serialize inherited-clock fixture");
        let mut plan = BakePlan::parse(&input).expect("valid inherited-clock plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 45 });
        let layer = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 2)
            .unwrap();
        assert!(
            (layer.transform.x - 55.0).abs() < 1e-4,
            "timed inherited track query should see the control-relative frame, got {}",
            layer.transform.x
        );
    }

    #[test]
    fn inherited_section_queries_use_target_relative_midpoints() {
        let input = json!({
            "version": 3,
            "settings": {"width": 640, "height": 360, "fps": 30, "sampleRate": 48000},
            "scenes": [{"id": 1, "duration": 120, "fps": 30}],
            "clips": [{
                "id": 1, "sceneId": 1, "type": "GroupControl", "start": 0,
                "duration": 120, "layer": 1, "midpoints": [60],
                "effects": [
                    {"id": "aviutl_anm_script", "known": true,
                     "params": {"track0": 0,
                                "scriptBody": "obj.ox = obj.getvalue(0, 0, 1)"},
                     "keyframes": {"track0": [
                         {"frame": 0, "value": 0}, {"frame": 120, "value": 120}
                     ]}},
                    {"id": "GroupControl", "known": true, "params": {"layerCount": 1}}
                ]
            }, {
                "id": 2, "sceneId": 1, "type": "rect", "start": 30,
                "duration": 90, "layer": 2, "midpoints": [30],
                "effects": [
                    {"id": "transform", "known": true, "params": {}},
                    {"id": "rect", "known": true, "params": {"sizeW": 20, "sizeH": 20}}
                ]
            }]
        });
        let document =
            crate::project::parse_project_document(&serde_json::to_vec(&input).unwrap()).unwrap();
        let mut plan = SceneRenderPlan::from_document(&document, 1).unwrap();
        let frame = plan.evaluate(60);
        let layer = frame
            .layers
            .iter()
            .find(|layer| layer.clip_id == 2)
            .unwrap();
        assert!(
            (layer.transform.x - 60.0).abs() < 1e-4,
            "section origin must be target-relative, got {}",
            layer.transform.x
        );
    }

    #[test]
    fn exhausted_script_allowance_is_reported_as_an_omission() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "clips": [{
                "id": 1, "layer": 0, "durationFrames": 30, "type": "rect",
                "effects": [
                    {"id": "aviutl_anm_script", "known": true,
                     "params": {"scriptBody": "while true do end"}},
                    {"id": "rect", "known": true, "params": {"sizeW": 20, "sizeH": 20}}
                ]
            }]
        }))
        .expect("serialize exhausted-budget fixture");
        let mut plan = BakePlan::parse(&input).expect("valid exhausted-budget plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        assert!(
            frame
                .omitted_animation
                .iter()
                .any(|reason| reason.contains("shared frame script allowance")),
            "{:?}",
            frame.omitted_animation
        );
    }

    #[test]
    fn an_unused_group_control_does_not_run_its_animation_or_omit_export() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "clips": [{
                "id": 1, "layer": 1, "durationFrames": 30, "type": "GroupControl",
                "effects": [
                    {"id": "aviutl_anm_script", "known": true,
                     "params": {"scriptBody": "while true do end"}},
                    {"id": "GroupControl", "known": true, "params": {"layerCount": 1}}
                ]
            }]
        }))
        .expect("serialize unused group fixture");
        let mut plan = BakePlan::parse(&input).expect("valid unused group plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        assert!(
            frame.omitted_animation.is_empty(),
            "{:?}",
            frame.omitted_animation
        );
    }

    #[test]
    fn a_group_animation_runtime_failure_is_reported_as_an_omission() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "width": 640,
            "height": 360,
            "clips": [{
                "id": 1, "layer": 1, "durationFrames": 30, "type": "GroupControl",
                "effects": [
                    {"id": "aviutl_anm_script", "known": true,
                     "params": {"scriptBody": "assert(false, 'boom')"}},
                    {"id": "GroupControl", "known": true, "params": {"layerCount": 1}}
                ]
            }, {
                "id": 2, "layer": 2, "durationFrames": 30, "type": "rect",
                "effects": [{"id": "rect", "known": true, "params": {"sizeW": 20, "sizeH": 20}}]
            }]
        }))
        .expect("serialize failing group fixture");
        let mut plan = BakePlan::parse(&input).expect("valid failing group plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        assert!(
            frame
                .omitted_animation
                .iter()
                .any(|reason| reason.contains("animation script failed")),
            "{:?}",
            frame.omitted_animation
        );
    }

    #[test]
    fn timed_and_untimed_queries_keep_the_same_transform_stage() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "width": 640,
            "height": 360,
            "clips": [{
                "id": 1, "layer": 0, "durationFrames": 30, "type": "rect",
                "effects": [
                    {"id": "transform", "known": true, "params": {"scale": 100},
                     "keyframes": {"scale": [
                         {"frame": 0, "value": 100}, {"frame": 29, "value": 100}
                     ]}},
                    {"id": "exo_zoom", "known": true,
                     "params": {"zoom": 200, "x": 100, "y": 100}},
                    {"id": "exo_rotation", "known": true, "params": {"rotationZ": 30}},
                    {"id": "aviutl_anm_script", "known": true,
                     "params": {"scriptBody": "assert(obj.getvalue('zoom') == 100); assert(obj.getvalue('zoom', obj.time) == 100); assert(obj.getvalue('rz') == 0); assert(obj.getvalue('rz', obj.time) == 0); obj.ox = 10"}},
                    {"id": "rect", "known": true, "params": {"sizeW": 20, "sizeH": 20}}
                ]
            }]
        }))
        .expect("serialize transform-query fixture");
        let mut plan = BakePlan::parse(&input).expect("valid transform-query plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        assert!(
            frame.omitted_animation.is_empty(),
            "{:?}",
            frame.omitted_animation
        );
        let layer = &frame.layers[0];
        assert!((layer.transform.scale_percent - 200.0).abs() < 1e-4);
        assert!((layer.transform.rotation_z - 30.0).abs() < 1e-4);
    }

    #[test]
    fn nonfinite_animation_transform_is_reported_as_an_omission() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "width": 640,
            "height": 360,
            "clips": [{
                "id": 1, "layer": 0, "durationFrames": 30, "type": "rect",
                "effects": [
                    {"id": "aviutl_anm_script", "known": true,
                     "params": {"scriptBody": "obj.ry = 1e100"}},
                    {"id": "rect", "known": true, "params": {"sizeW": 20, "sizeH": 20}}
                ]
            }]
        }))
        .expect("serialize non-finite fixture");
        let mut plan = BakePlan::parse(&input).expect("valid non-finite plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        assert!(
            frame
                .omitted_animation
                .iter()
                .any(|reason| reason.contains("non-finite transform")),
            "{:?}",
            frame.omitted_animation
        );
    }

    #[test]
    fn audio_only_group_targets_do_not_evaluate_visual_animations() {
        let input = serde_json::to_vec(&json!({
            "fps": 30.0,
            "width": 640,
            "height": 360,
            "clips": [{
                "id": 1, "layer": 1, "durationFrames": 30, "type": "GroupControl",
                "effects": [
                    {"id": "aviutl_anm_script", "known": true,
                     "params": {"scriptBody": "obj.ry = 1e100"}},
                    {"id": "GroupControl", "known": true, "params": {"layerCount": 1}}
                ]
            }, {
                "id": 2, "layer": 2, "durationFrames": 30, "type": "audio",
                "effects": [{"id": "audio", "known": true, "params": {}}]
            }]
        }))
        .expect("serialize audio-group fixture");
        let mut plan = BakePlan::parse(&input).expect("valid audio-group plan");
        let frame = plan.compute_frame(EvaluationKey { current_frame: 0 });
        assert!(
            frame.omitted_animation.is_empty(),
            "{:?}",
            frame.omitted_animation
        );
    }

    #[test]
    fn lowest_active_camera_control_owns_the_scene_camera() {
        let cameras = [(1, 5, 10), (2, 2, 30)]
            .into_iter()
            .map(|(id, layer, z)| {
                json!({
                    "id": id,
                    "layer": layer,
                    "durationFrames": 120,
                    "type": "camera_control",
                    "effects": [{
                        "id": "camera_control",
                        "known": true,
                        "params": {
                            "x": 10,
                            "y": 20,
                            "z": z,
                            "tx": -30,
                            "ty": -40,
                            "tz": 50,
                            "roll": 12,
                            "fov": 60
                        }
                    }]
                })
            })
            .collect::<Vec<_>>();
        let input = serde_json::to_vec(&json!({"fps": 60.0, "height": 720, "clips": cameras}))
            .expect("serialize camera-control fixture");
        let mut plan = BakePlan::parse(&input).expect("valid camera-control plan");
        let camera = plan
            .compute_frame(EvaluationKey { current_frame: 0 })
            .camera
            .expect("active camera control");
        assert_eq!((camera.position_x, camera.position_y), (10.0, -20.0));
        assert!((camera.position_z - 653.5383).abs() < 0.001);
        assert_eq!(
            (camera.target_x, camera.target_y, camera.target_z),
            (-30.0, 40.0, 50.0)
        );
        assert_eq!(camera.roll_degrees, 12.0);
        assert_eq!(camera.field_of_view_degrees, 60.0);
    }

    #[test]
    fn camera_control_parameters_fall_back_to_the_legacy_camera_effect() {
        let input = serde_json::to_vec(&json!({
            "fps": 60.0,
            "height": 720,
            "clips": [{
                "id": 1,
                "layer": 1,
                "durationFrames": 120,
                "type": "camera",
                "effects": [{
                    "id": "camera",
                    "known": true,
                    "params": {"x": 40, "y": 20, "fov": 60}
                }, {
                    "id": "camera_control",
                    "known": true,
                    "params": {"x": 10}
                }]
            }]
        }))
        .expect("serialize legacy camera fixture");
        let mut plan = BakePlan::parse(&input).expect("valid legacy camera plan");
        let camera = plan
            .compute_frame(EvaluationKey { current_frame: 0 })
            .camera
            .expect("legacy camera control");
        assert_eq!((camera.position_x, camera.position_y), (10.0, -20.0));
        assert_eq!(camera.field_of_view_degrees, 60.0);
    }

    #[test]
    fn on_demand_selection_uses_temporal_buckets() {
        let input = serde_json::to_vec(&json!({
            "fps": 60.0,
            "clips": (0..1000).map(|index| json!({
                "id": index,
                "startFrame": index * 240,
                "durationFrames": 30
            })).collect::<Vec<_>>()
        }))
        .expect("serialize bucket fixture");
        let mut plan = BakePlan::parse(&input).expect("valid plan");
        let result = plan.compute_frame(EvaluationKey {
            current_frame: 500 * 240 + 5,
        });
        assert_eq!(result.layers.len(), 1);
        assert_eq!(result.layers[0].clip_id, 500);
    }
}
