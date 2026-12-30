use freya_nle_audio::{TimelineAudioMixer, TimelineAudioSource};
use freya_nle_core::api::{
    AnimationRasterPlan, CameraRenderPlan, MediaPlaybackPlan, ProceduralObjectRenderPlan,
    ScriptRenderPlan, ShapeRenderPlan, TextRenderPlan,
};
use freya_nle_core::exo::{MAX_SCRIPT_DIMENSION, ScriptAudio, ScriptPixels};
use freya_nle_media::{VideoDecoder, VideoFrame, decode_image};
use freya_nle_render::{
    BlendMode, LayerCrop, LayerTransform, ScriptFrameBuffer, TextRasterizer, VisualEffect,
    rasterize_procedural_object, rasterize_script_layer, rasterize_shape,
};
use std::collections::{HashMap, HashSet, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

const MAX_NATIVE_CANVAS_CACHE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecodeKind {
    Image,
    Video,
}

#[derive(Debug, Clone)]
pub enum PreviewContent {
    Media {
        path: PathBuf,
        kind: DecodeKind,
        playback: MediaPlaybackPlan,
    },
    Shape {
        plan: ShapeRenderPlan,
        timestamp_seconds: f64,
    },
    Text {
        plan: TextRenderPlan,
    },
    Procedural {
        plan: ProceduralObjectRenderPlan,
        timestamp_seconds: f64,
    },
    /// An ExEdit custom-object script: evaluated and rasterized in one step. The
    /// plan is boxed to keep the enum's variants near each other in size.
    Script {
        plan: Box<ScriptRenderPlan>,
    },
    NativeCanvas {
        width: u32,
        height: u32,
    },
    Scene {
        scene: Arc<PreviewScene>,
    },
}

#[derive(Debug, Clone)]
pub struct PreviewScene {
    pub instance_key: u64,
    /// Root timeline input, shared by nested layers, masks and frame buffers.
    pub script_audio: Option<Arc<ScriptAudioPlan>>,
    pub width: u32,
    pub height: u32,
    pub camera: Option<CameraRenderPlan>,
    pub opaque_background: bool,
    pub layers: Vec<PreviewSource>,
}

/// Fingerprint of external media metadata referenced by a scene. The planned
/// scene stays equal when a file is replaced in place, so the preview request
/// deduplicator also compares this stamp.
fn preview_media_stamp(scene: &PreviewScene) -> u64 {
    fn visit(
        scene: &PreviewScene,
        seen: &mut HashSet<*const PreviewScene>,
        hasher: &mut DefaultHasher,
    ) {
        if !seen.insert(scene as *const PreviewScene) {
            return;
        }
        scene.instance_key.hash(hasher);
        for source in &scene.layers {
            match &source.content {
                PreviewContent::Media { path, .. } => {
                    path.hash(hasher);
                    match std::fs::metadata(path) {
                        Ok(metadata) => {
                            metadata.len().hash(hasher);
                            metadata
                                .modified()
                                .ok()
                                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|duration| duration.as_nanos())
                                .hash(hasher);
                        }
                        Err(_) => 0u8.hash(hasher),
                    }
                }
                PreviewContent::Scene { scene } => visit(scene, seen, hasher),
                _ => {}
            }
            if let Some(mask) = &source.mask {
                visit(mask, seen, hasher);
            }
        }
    }
    let mut hasher = DefaultHasher::new();
    visit(scene, &mut HashSet::new(), &mut hasher);
    hasher.finish()
}

type SceneEqPairs = HashMap<(usize, usize), bool>;

impl PartialEq for PreviewScene {
    fn eq(&self, other: &Self) -> bool {
        preview_scene_eq(self, other, &mut SceneEqPairs::new())
    }
}

impl PartialEq for PreviewSource {
    fn eq(&self, other: &Self) -> bool {
        preview_source_eq(self, other, &mut SceneEqPairs::new())
    }
}

impl PartialEq for PreviewContent {
    fn eq(&self, other: &Self) -> bool {
        preview_content_eq(self, other, &mut SceneEqPairs::new())
    }
}

fn preview_scene_eq(left: &PreviewScene, right: &PreviewScene, seen: &mut SceneEqPairs) -> bool {
    if std::ptr::eq(left, right) {
        return true;
    }
    let pair = (
        left as *const PreviewScene as usize,
        right as *const PreviewScene as usize,
    );
    if let Some(&equal) = seen.get(&pair) {
        return equal;
    }
    // An optimistic entry terminates repeated visits through shared references.
    seen.insert(pair, true);
    let equal = left.instance_key == right.instance_key
        && left.script_audio == right.script_audio
        && left.width == right.width
        && left.height == right.height
        && left.camera == right.camera
        && left.opaque_background == right.opaque_background
        && left.layers.len() == right.layers.len()
        && left
            .layers
            .iter()
            .zip(&right.layers)
            .all(|(left, right)| preview_source_eq(left, right, seen));
    seen.insert(pair, equal);
    equal
}

fn preview_source_eq(left: &PreviewSource, right: &PreviewSource, seen: &mut SceneEqPairs) -> bool {
    left.clip_id == right.clip_id
        && left.animation == right.animation
        && preview_content_eq(&left.content, &right.content, seen)
        && left.timeline_layer == right.timeline_layer
        && left.transform == right.transform
        && left.blend_mode == right.blend_mode
        && left.crop == right.crop
        && match (&left.mask, &right.mask) {
            (Some(left), Some(right)) => preview_scene_eq(left, right, seen),
            (None, None) => true,
            _ => false,
        }
        && left.effects == right.effects
}

fn preview_content_eq(
    left: &PreviewContent,
    right: &PreviewContent,
    seen: &mut SceneEqPairs,
) -> bool {
    match (left, right) {
        (
            PreviewContent::Media {
                path: left_path,
                kind: left_kind,
                playback: left_playback,
            },
            PreviewContent::Media {
                path: right_path,
                kind: right_kind,
                playback: right_playback,
            },
        ) => left_path == right_path && left_kind == right_kind && left_playback == right_playback,
        (
            PreviewContent::Shape {
                plan: left_plan,
                timestamp_seconds: left_time,
            },
            PreviewContent::Shape {
                plan: right_plan,
                timestamp_seconds: right_time,
            },
        ) => left_plan == right_plan && left_time == right_time,
        (PreviewContent::Text { plan: left_plan }, PreviewContent::Text { plan: right_plan }) => {
            left_plan == right_plan
        }
        (
            PreviewContent::Procedural {
                plan: left_plan,
                timestamp_seconds: left_time,
            },
            PreviewContent::Procedural {
                plan: right_plan,
                timestamp_seconds: right_time,
            },
        ) => left_plan == right_plan && left_time == right_time,
        (
            PreviewContent::Script { plan: left_plan },
            PreviewContent::Script { plan: right_plan },
        ) => left_plan == right_plan,
        (
            PreviewContent::NativeCanvas {
                width: left_width,
                height: left_height,
            },
            PreviewContent::NativeCanvas {
                width: right_width,
                height: right_height,
            },
        ) => left_width == right_width && left_height == right_height,
        (
            PreviewContent::Scene { scene: left_scene },
            PreviewContent::Scene { scene: right_scene },
        ) => preview_scene_eq(left_scene, right_scene, seen),
        _ => false,
    }
}

impl PreviewScene {
    pub(crate) fn has_scripts(&self) -> bool {
        self.has_scripts_in(&mut HashSet::new())
    }

    fn has_scripts_in(&self, seen: &mut HashSet<usize>) -> bool {
        if !seen.insert(self as *const Self as usize) {
            return false;
        }
        self.layers.iter().any(|layer| {
            layer.animation.is_some()
                || layer
                    .mask
                    .as_deref()
                    .is_some_and(|mask| mask.has_scripts_in(seen))
                || match &layer.content {
                    PreviewContent::Script { .. } => true,
                    PreviewContent::Scene { scene } => scene.has_scripts_in(seen),
                    _ => false,
                }
        })
    }
}

/// Kept in scene equality so editing a sound clip refreshes a stationary image.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptAudioPlan {
    pub(crate) frame: i32,
    pub(crate) fps: f64,
    pub(crate) sample_rate: u32,
    pub(crate) sources: Vec<TimelineAudioSource>,
}

impl ScriptAudioPlan {
    fn mix(&self, mixer: &mut TimelineAudioMixer) -> Result<Arc<ScriptAudio>, String> {
        let rate = self.sample_rate;
        let (_, samples) = ScriptAudio::sample_window(self.frame, self.fps, rate)
            .ok_or("invalid script audio timing")?;
        let block = mixer
            .mix_frame_with_sample_count_and_plugin_block_size(
                self.frame,
                self.fps,
                rate,
                samples,
                1024,
                &self.sources,
            )
            .map_err(|error| format!("script audio timing: {error:?}"))?;
        // As in playback, a missing stream silences that track, not the mix.
        ScriptAudio::from_stereo(rate, &block.samples)
            .map(Arc::new)
            .ok_or_else(|| "invalid script mix block".into())
    }
}

#[derive(Debug, Clone)]
pub struct PreviewSource {
    pub clip_id: i32,
    /// CPU animation prefix and number of baked GPU passes it replaces on success.
    pub animation: Option<(Box<AnimationRasterPlan>, usize)>,
    pub content: PreviewContent,
    pub timeline_layer: i32,
    pub transform: LayerTransform,
    pub blend_mode: BlendMode,
    pub crop: LayerCrop,
    pub mask: Option<Arc<PreviewScene>>,
    pub effects: Vec<VisualEffect>,
}

impl PreviewSource {
    pub fn render_cache_key(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.clip_id.hash(&mut hasher);
        if let Some((plan, passes)) = &self.animation {
            passes.hash(&mut hasher);
            for step in &plan.scripts {
                step.reset_state.hash(&mut hasher);
                step.state_prefix.len().hash(&mut hasher);
                for seed in &step.state_prefix {
                    seed.size.hash(&mut hasher);
                    seed.failed.hash(&mut hasher);
                    hash_script_plan(&seed.script, &mut hasher);
                }
                step.replay.hash(&mut hasher);
                hash_script_plan(&step.script, &mut hasher);
            }
        }
        match &self.content {
            PreviewContent::Media { path, kind, .. } => {
                path.hash(&mut hasher);
                kind.hash(&mut hasher);
            }
            PreviewContent::Shape { plan, .. } => {
                "rect".hash(&mut hasher);
                std::mem::discriminant(&plan.kind).hash(&mut hasher);
                plan.width.to_bits().hash(&mut hasher);
                plan.height.to_bits().hash(&mut hasher);
                plan.sides.hash(&mut hasher);
                plan.sweep_degrees.to_bits().hash(&mut hasher);
                plan.corner_radius.to_bits().hash(&mut hasher);
                plan.inner_radius_percent.to_bits().hash(&mut hasher);
                plan.rotation_degrees.to_bits().hash(&mut hasher);
                plan.normalize_vertices.hash(&mut hasher);
                plan.even_sides_half_step.hash(&mut hasher);
                plan.edge_padding.to_bits().hash(&mut hasher);
                hash_color(plan.fill_color, &mut hasher);
                plan.use_gradient.hash(&mut hasher);
                hash_color(plan.gradient_color, &mut hasher);
                std::mem::discriminant(&plan.gradient_kind).hash(&mut hasher);
                hash_color(plan.stroke_color, &mut hasher);
                plan.stroke_width.to_bits().hash(&mut hasher);
                plan.dash_length.to_bits().hash(&mut hasher);
                plan.dash_space.to_bits().hash(&mut hasher);
            }
            PreviewContent::Text { plan } => {
                "text".hash(&mut hasher);
                plan.content.hash(&mut hasher);
                // The runs carry what a text script changed for this frame: two
                // frames can share `content` while a script recolours a run, and
                // without them the preview keeps the cached texture.
                plan.runs_authoritative.hash(&mut hasher);
                plan.runs.len().hash(&mut hasher);
                hash_text_runs(&plan.runs, &mut hasher);
                plan.font_family.hash(&mut hasher);
                plan.font_size.to_bits().hash(&mut hasher);
                plan.bold.hash(&mut hasher);
                plan.italic.hash(&mut hasher);
                plan.letter_spacing.to_bits().hash(&mut hasher);
                plan.line_spacing.to_bits().hash(&mut hasher);
                std::mem::discriminant(&plan.alignment).hash(&mut hasher);
                hash_color(plan.color, &mut hasher);
                plan.outline_enabled.hash(&mut hasher);
                hash_color(plan.outline_color, &mut hasher);
                plan.outline_width.to_bits().hash(&mut hasher);
                plan.shadow_enabled.hash(&mut hasher);
                hash_color(plan.shadow_color, &mut hasher);
                plan.shadow_offset_x.to_bits().hash(&mut hasher);
                plan.shadow_offset_y.to_bits().hash(&mut hasher);
                plan.background_enabled.hash(&mut hasher);
                hash_color(plan.background_color, &mut hasher);
                plan.background_radius.to_bits().hash(&mut hasher);
                plan.background_padding_x.to_bits().hash(&mut hasher);
                plan.background_padding_y.to_bits().hash(&mut hasher);
            }
            PreviewContent::Procedural { plan, .. } => {
                "procedural".hash(&mut hasher);
                hash_procedural_plan(plan, &mut hasher);
            }
            PreviewContent::Script { plan } => {
                "script".hash(&mut hasher);
                hash_script_plan(plan, &mut hasher);
            }
            PreviewContent::NativeCanvas { width, height } => {
                "native-canvas".hash(&mut hasher);
                width.hash(&mut hasher);
                height.hash(&mut hasher);
            }
            PreviewContent::Scene { scene } => {
                "scene".hash(&mut hasher);
                scene.instance_key.hash(&mut hasher);
            }
        }
        self.effects.hash(&mut hasher);
        hasher.finish()
    }

    fn label(&self) -> String {
        match &self.content {
            PreviewContent::Media { path, .. } => path.display().to_string(),
            PreviewContent::Shape { .. } => "procedural shape".to_owned(),
            PreviewContent::Text { .. } => "text object".to_owned(),
            PreviewContent::Procedural { plan, .. } => match plan {
                ProceduralObjectRenderPlan::TrackLine(_) => "track line object".to_owned(),
                ProceduralObjectRenderPlan::ParticleField(_) => "particle field object".to_owned(),
                ProceduralObjectRenderPlan::RadialLines(_) => "radial lines object".to_owned(),
                ProceduralObjectRenderPlan::LensFlare(_) => "lens flare object".to_owned(),
            },
            PreviewContent::Script { plan } => {
                format!("ExEdit script {}", plan.script_name)
            }
            PreviewContent::NativeCanvas { .. } => "native package object".to_owned(),
            PreviewContent::Scene { scene } => format!("nested scene {}", scene.instance_key),
        }
    }
}

/// Hashes the parts of a run that change the pixels.
fn hash_text_runs(runs: &[freya_nle_core::api::TextRun], hasher: &mut DefaultHasher) {
    for run in runs {
        run.text.hash(hasher);
        hash_color(run.color, hasher);
        hash_color(run.outline_color, hasher);
        run.font_size.to_bits().hash(hasher);
        run.letter_spacing.to_bits().hash(hasher);
        run.font_family.hash(hasher);
        run.outline_width.map(f32::to_bits).hash(hasher);
        run.bold.hash(hasher);
        run.italic.hash(hasher);
        run.strikethrough.hash(hasher);
        run.line_spacing.map(f32::to_bits).hash(hasher);
        run.emoji.hash(hasher);
        run.x_scale.to_bits().hash(hasher);
        run.y_scale.to_bits().hash(hasher);
        run.rotation.to_bits().hash(hasher);
        match run.anchor {
            freya_nle_core::api::TextAnchor::Flow => 0_u8.hash(hasher),
            freya_nle_core::api::TextAnchor::At { x, y } => {
                1_u8.hash(hasher);
                x.to_bits().hash(hasher);
                y.to_bits().hash(hasher);
            }
            freya_nle_core::api::TextAnchor::Reset => 2_u8.hash(hasher),
        }
        if let Some(ruby) = &run.ruby {
            ruby.block.hash(hasher);
            ruby.base.hash(hasher);
            ruby.scale.to_bits().hash(hasher);
            ruby.expand.hash(hasher);
        }
    }
}

fn hash_color(color: freya_nle_core::api::RgbaColor, hasher: &mut DefaultHasher) {
    color.red.hash(hasher);
    color.green.hash(hasher);
    color.blue.hash(hasher);
    color.alpha.hash(hasher);
}

fn hash_script_plan(plan: &ScriptRenderPlan, hasher: &mut DefaultHasher) {
    plan.options.hash(hasher);
    plan.saving.hash(hasher);
    plan.script_name.hash(hasher);
    plan.body.hash(hasher);
    for (name, value) in &plan.tracks {
        name.hash(hasher);
        value.to_bits().hash(hasher);
    }
    for (name, value) in &plan.checks {
        name.hash(hasher);
        value.hash(hasher);
    }
    plan.param.hash(hasher);
    plan.dialog.hash(hasher);
    plan.module_dir.hash(hasher);
    plan.module_root.hash(hasher);
    plan.module_code_page.hash(hasher);
    plan.screen.hash(hasher);
    plan.fps.to_bits().hash(hasher);
    plan.layer.hash(hasher);
    plan.object_id.hash(hasher);
    plan.frame.hash(hasher);
    plan.totalframe.hash(hasher);
    // The baked base (including its keyframe curve) and the camera are inputs the
    // script reads: an edit to the object's transform or the camera must invalidate
    // the cached texture even at an unchanged frame.
    if let Some(base) = &plan.base {
        base.x.to_bits().hash(hasher);
        base.y.to_bits().hash(hasher);
        base.z.to_bits().hash(hasher);
        base.rx.to_bits().hash(hasher);
        base.ry.to_bits().hash(hasher);
        base.rz.to_bits().hash(hasher);
        base.cx.to_bits().hash(hasher);
        base.cy.to_bits().hash(hasher);
        base.cz.to_bits().hash(hasher);
        base.zoom.to_bits().hash(hasher);
        base.aspect.to_bits().hash(hasher);
        base.alpha.to_bits().hash(hasher);
        for (name, curve) in base.curve.iter() {
            name.hash(hasher);
            curve.fps.to_bits().hash(hasher);
            curve.points.hash(hasher);
            curve.expression_source().hash(hasher);
        }
    }
    if let Some(camera) = &plan.camera {
        camera.x.to_bits().hash(hasher);
        camera.y.to_bits().hash(hasher);
        camera.z.to_bits().hash(hasher);
        camera.tx.to_bits().hash(hasher);
        camera.ty.to_bits().hash(hasher);
        camera.tz.to_bits().hash(hasher);
        camera.roll.to_bits().hash(hasher);
        camera.fov.to_bits().hash(hasher);
    }
}

fn hash_procedural_plan(plan: &ProceduralObjectRenderPlan, hasher: &mut DefaultHasher) {
    match plan {
        ProceduralObjectRenderPlan::TrackLine(plan) => {
            "track_line".hash(hasher);
            for value in [
                plan.width,
                plan.height,
                plan.start_x,
                plan.start_y,
                plan.end_x,
                plan.end_y,
                plan.line_width,
                plan.dash_length,
                plan.dash_space,
            ] {
                value.to_bits().hash(hasher);
            }
            plan.arrow.hash(hasher);
            hash_color(plan.color, hasher);
        }
        ProceduralObjectRenderPlan::ParticleField(plan) => {
            "particle_field".hash(hasher);
            for value in [
                plan.width,
                plan.height,
                plan.speed,
                plan.particle_size,
                plan.spread,
            ] {
                value.to_bits().hash(hasher);
            }
            plan.count.hash(hasher);
            plan.seed.hash(hasher);
            plan.relative_frame.hash(hasher);
            hash_color(plan.color, hasher);
        }
        ProceduralObjectRenderPlan::RadialLines(plan) => {
            "radial_lines".hash(hasher);
            for value in [
                plan.width,
                plan.height,
                plan.min_length,
                plan.max_length,
                plan.thickness,
                plan.randomness,
                plan.center_x,
                plan.center_y,
                plan.spin_speed,
            ] {
                value.to_bits().hash(hasher);
            }
            plan.line_count.hash(hasher);
            plan.seed.hash(hasher);
            plan.relative_frame.hash(hasher);
            hash_color(plan.color, hasher);
        }
        ProceduralObjectRenderPlan::LensFlare(plan) => {
            "lens_flare".hash(hasher);
            for value in [
                plan.width,
                plan.height,
                plan.center_x,
                plan.center_y,
                plan.radius,
                plan.strength,
            ] {
                value.to_bits().hash(hasher);
            }
            plan.ghosts.hash(hasher);
            hash_color(plan.color, hasher);
        }
    }
}

struct DecodeRequest {
    generation: u64,
    scene: PreviewScene,
    export_audio: Option<std::sync::mpsc::Receiver<Arc<ScriptAudio>>>,
}

struct DecodeQueue {
    state: Mutex<DecodeQueueState>,
    ready: Condvar,
}

struct DecodeQueueState {
    request: Option<DecodeRequest>,
    stopped: bool,
    reset: bool,
    image_budget: usize,
}

enum DecodeWork {
    Reset,
    Frame(DecodeRequest, usize),
}

impl DecodeQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(DecodeQueueState {
                request: None,
                stopped: false,
                reset: false,
                image_budget: 512 * 1024 * 1024,
            }),
            ready: Condvar::new(),
        }
    }

    fn submit(&self, request: DecodeRequest) {
        let mut state = self.state.lock().expect("decode queue lock");
        if !state.stopped {
            state.request = Some(request);
            self.ready.notify_one();
        }
    }

    fn take(&self) -> Option<DecodeWork> {
        let mut state = self.state.lock().expect("decode queue lock");
        loop {
            if state.stopped {
                return None;
            }
            if std::mem::take(&mut state.reset) {
                return Some(DecodeWork::Reset);
            }
            if let Some(request) = state.request.take() {
                return Some(DecodeWork::Frame(request, state.image_budget));
            }
            state = self.ready.wait(state).expect("decode queue wait");
        }
    }

    fn clear(&self) {
        let mut state = self.state.lock().expect("decode queue lock");
        state.request = None;
        state.reset = true;
        self.ready.notify_one();
    }

    fn set_image_budget(&self, bytes: usize) {
        let mut state = self.state.lock().expect("decode queue lock");
        if state.image_budget != bytes {
            state.image_budget = bytes;
            state.reset = true;
            self.ready.notify_one();
        }
    }

    fn stop(&self) {
        let mut state = self.state.lock().expect("decode queue lock");
        state.stopped = true;
        state.request = None;
        self.ready.notify_one();
    }
}

struct DecodeResult {
    generation: u64,
    batch: PreviewBatch,
}

#[derive(Clone)]
pub enum DecodedContent {
    Frame(Arc<VideoFrame>),
    Scene(Arc<DecodedScene>),
}

#[derive(Clone)]
pub struct DecodedLayer {
    pub cache_key: u64,
    /// True only when this layer actually sampled earlier timeline layers.
    pub reads_frame: bool,
    /// Direct frame writes bypass the object's effects, transform and camera.
    pub screen_space: bool,
    pub timeline_layer: i32,
    pub transform: LayerTransform,
    pub blend_mode: BlendMode,
    pub crop: LayerCrop,
    pub mask: Option<Arc<DecodedScene>>,
    pub effects: Vec<VisualEffect>,
    pub content: DecodedContent,
}

impl DecodedLayer {
    fn screen_pixels(
        key: u64,
        timeline_layer: i32,
        frame: Arc<VideoFrame>,
        reads_frame: bool,
    ) -> Self {
        let mut stamp = DefaultHasher::new();
        (key, "frm", frame.width, frame.height, &frame.rgba).hash(&mut stamp);
        Self {
            cache_key: stamp.finish(),
            reads_frame,
            screen_space: true,
            timeline_layer,
            transform: LayerTransform::default(),
            blend_mode: BlendMode::Normal,
            crop: LayerCrop::default(),
            mask: None,
            effects: Vec::new(),
            content: DecodedContent::Frame(frame),
        }
    }
}

#[derive(Clone)]
pub struct DecodedScene {
    pub instance_key: u64,
    pub width: u32,
    pub height: u32,
    pub camera: Option<CameraRenderPlan>,
    pub opaque_background: bool,
    pub layers: Vec<DecodedLayer>,
}

pub fn frame_buffer_scene(
    instance_key: u64,
    width: u32,
    height: u32,
    camera: Option<CameraRenderPlan>,
    timeline_layer: i32,
    clear_below: bool,
    sources: &[PreviewSource],
) -> PreviewScene {
    PreviewScene {
        instance_key,
        script_audio: None,
        width,
        height,
        camera,
        opaque_background: clear_below,
        layers: sources
            .iter()
            .filter(|source| source.timeline_layer < timeline_layer)
            .cloned()
            .collect(),
    }
}

pub fn upper_object_mask_scene(
    instance_key: u64,
    width: u32,
    height: u32,
    camera: Option<CameraRenderPlan>,
    timeline_layer: i32,
    sources: &[PreviewSource],
) -> Option<PreviewScene> {
    let mask_layer = sources
        .iter()
        .filter(|source| source.timeline_layer < timeline_layer)
        .map(|source| source.timeline_layer)
        .max()?;
    let mut source = sources
        .iter()
        .find(|source| source.timeline_layer == mask_layer)?
        .clone();
    source.mask = None;
    Some(PreviewScene {
        instance_key,
        script_audio: None,
        width,
        height,
        camera,
        opaque_background: false,
        layers: vec![source],
    })
}

pub struct PreviewBatch {
    pub generation: u64,
    pub scene: DecodedScene,
    pub errors: Vec<String>,
}

pub struct MediaPreview {
    request_queue: Arc<DecodeQueue>,
    completed: Arc<Mutex<Option<DecodeResult>>>,
    worker: Option<JoinHandle<()>>,
    requested: Option<PreviewScene>,
    requested_media_stamp: Option<u64>,
    generation: u64,
    minimum_valid_generation: u64,
    displayed_generation: u64,
}

type CaptureFrame<'a> = dyn FnMut(&DecodedScene, i32) -> Result<ScriptPixels, String> + 'a;

fn no_capture(_: &DecodedScene, _: i32) -> Result<ScriptPixels, String> {
    Err("a composed frame requires a preview surface".into())
}

impl MediaPreview {
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self::with_capture(wake, no_capture)
    }

    pub(crate) fn with_capture(
        wake: Arc<dyn Fn() + Send + Sync>,
        mut capture: impl FnMut(&DecodedScene, i32) -> Result<ScriptPixels, String> + Send + 'static,
    ) -> Self {
        let request_queue = Arc::new(DecodeQueue::new());
        let completed = Arc::new(Mutex::new(None));
        let worker_completed = Arc::clone(&completed);
        let worker_queue = Arc::clone(&request_queue);
        let worker = thread::Builder::new()
            .name("freya-nle-media-preview".to_owned())
            .spawn(move || run_worker(worker_queue, worker_completed, wake, &mut capture))
            .expect("media preview worker must start");
        Self {
            request_queue,
            completed,
            worker: Some(worker),
            requested: None,
            requested_media_stamp: None,
            generation: 0,
            minimum_valid_generation: 0,
            displayed_generation: 0,
        }
    }

    pub fn request(&mut self, scene: PreviewScene) {
        let stamp = preview_media_stamp(&scene);
        if self.requested.as_ref() == Some(&scene) && self.requested_media_stamp == Some(stamp) {
            return;
        }
        self.request_fresh(scene);
    }

    pub fn request_fresh(&mut self, scene: PreviewScene) {
        self.submit(scene, None);
    }

    /// Reject completions of requests already in flight without clearing decoder
    /// caches. Playback calls this when a document revision makes an older result
    /// stale, then submits the revised scene as a fresh request.
    pub fn invalidate_pending(&mut self) {
        self.minimum_valid_generation = self.generation.wrapping_add(1);
    }

    /// Use the encoder's own mix, including its exact audio clock and plugin
    /// history. Only the decode worker waits for it, and only on first use.
    pub fn request_export(
        &mut self,
        scene: PreviewScene,
        audio: std::sync::mpsc::Receiver<Arc<ScriptAudio>>,
    ) {
        self.submit(scene, Some(audio));
    }

    fn submit(
        &mut self,
        scene: PreviewScene,
        export_audio: Option<std::sync::mpsc::Receiver<Arc<ScriptAudio>>>,
    ) {
        self.requested_media_stamp = Some(preview_media_stamp(&scene));
        self.requested = Some(scene.clone());
        self.generation = self.generation.wrapping_add(1);
        self.request_queue.submit(DecodeRequest {
            generation: self.generation,
            scene,
            export_audio,
        });
    }

    pub fn poll(&mut self) -> Option<PreviewBatch> {
        let result = self
            .completed
            .lock()
            .expect("completed preview lock")
            .take()?;
        self.accepts_completed_generation(result.generation)
            .then_some(result.batch)
    }

    pub fn set_cache_size_mb(&mut self, megabytes: usize) {
        self.request_queue
            .set_image_budget(megabytes.saturating_mul(1024 * 1024));
    }

    fn accepts_completed_generation(&mut self, generation: u64) -> bool {
        if generation < self.minimum_valid_generation || generation <= self.displayed_generation {
            return false;
        }
        self.displayed_generation = generation;
        true
    }

    pub fn reset(&mut self) {
        self.requested = None;
        self.requested_media_stamp = None;
        self.generation = self.generation.wrapping_add(1);
        self.minimum_valid_generation = self.generation;
        self.displayed_generation = self.generation;
        self.request_queue.clear();
        self.completed
            .lock()
            .expect("completed preview lock")
            .take();
    }
}

impl Drop for MediaPreview {
    fn drop(&mut self) {
        self.request_queue.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_worker(
    queue: Arc<DecodeQueue>,
    completed: Arc<Mutex<Option<DecodeResult>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    capture: &mut CaptureFrame<'_>,
) {
    let mut videos = VideoCache::new();
    let mut images = ImageCache::default();
    let mut native_canvases = HashMap::<(u32, u32), Arc<VideoFrame>>::new();
    let mut mixer = TimelineAudioMixer::default();
    let text = TextRasterizer::new();
    while let Some(work) = queue.take() {
        let (request, image_budget) = match work {
            DecodeWork::Reset => {
                videos.clear();
                images.clear();
                native_canvases.clear();
                mixer = TimelineAudioMixer::default();
                continue;
            }
            DecodeWork::Frame(request, budget) => (request, budget),
        };
        let mut active_videos = HashSet::new();
        collect_video_paths(&request.scene, &mut active_videos);
        videos.retain(|path, _| active_videos.contains(path));
        images.set_budget(image_budget);
        let mut errors = Vec::new();
        let plan = request.scene.script_audio.clone();
        let audio = std::cell::OnceCell::new();
        let mut read_audio = || {
            audio
                .get_or_init(|| {
                    if let Some(receiver) = &request.export_audio {
                        return receiver
                            .recv()
                            .map_err(|_| "export audio unavailable".to_owned());
                    }
                    plan.as_ref()
                        .ok_or("no timeline audio plan")?
                        .mix(&mut mixer)
                })
                .clone()
        };
        let scene = decode_with_capture(
            request.scene,
            &mut videos,
            &mut images,
            &mut native_canvases,
            &text,
            &mut errors,
            &mut FrameReaders {
                capture,
                audio: &mut read_audio,
            },
        );
        let batch = PreviewBatch {
            generation: request.generation,
            scene,
            errors,
        };
        *completed.lock().expect("completed preview lock") = Some(DecodeResult {
            generation: request.generation,
            batch,
        });
        (wake)();
    }
}

fn collect_video_paths(scene: &PreviewScene, paths: &mut HashSet<PathBuf>) {
    collect_video_paths_in(scene, paths, &mut HashSet::new());
}

fn collect_video_paths_in(
    scene: &PreviewScene,
    paths: &mut HashSet<PathBuf>,
    seen: &mut HashSet<usize>,
) {
    if !seen.insert(scene as *const PreviewScene as usize) {
        return;
    }
    for source in &scene.layers {
        match &source.content {
            PreviewContent::Media {
                path,
                kind: DecodeKind::Video,
                ..
            } => {
                paths.insert(path.clone());
            }
            PreviewContent::Scene { scene } => collect_video_paths_in(scene, paths, seen),
            _ => {}
        }
        if let Some(mask) = &source.mask {
            collect_video_paths_in(mask, paths, seen);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ImageStamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
}

struct CachedImage {
    frame: Arc<VideoFrame>,
    access: u64,
    stamp: Option<ImageStamp>,
}

fn image_stamp(path: &PathBuf) -> Option<ImageStamp> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(ImageStamp {
        modified: metadata.modified().ok(),
        len: metadata.len(),
    })
}

struct CachedVideo {
    decoder: VideoDecoder,
    stamp: Option<ImageStamp>,
}

type VideoCache = HashMap<PathBuf, CachedVideo>;

#[derive(Default)]
struct ImageCache {
    frames: HashMap<PathBuf, CachedImage>,
    bytes: usize,
    budget: usize,
    access: u64,
}

impl ImageCache {
    fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
        self.access = 0;
    }

    fn set_budget(&mut self, budget: usize) {
        self.budget = budget;
        self.evict_to(budget);
    }

    fn evict_to(&mut self, bytes: usize) {
        while self.bytes > bytes {
            let Some(path) = self
                .frames
                .iter()
                .min_by_key(|(_, entry)| entry.access)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            if let Some(entry) = self.frames.remove(&path) {
                self.bytes -= entry.frame.rgba.len();
            }
        }
    }

    fn get(&mut self, path: &PathBuf) -> Option<Arc<VideoFrame>> {
        let cached_stamp = self.frames.get(path)?.stamp;
        // A file replaced under the same path (or restored after being missing)
        // changes its metadata. Drop that entry so the caller decodes it again
        // instead of replaying stale pixels for the new document revision.
        if let (Some(cached), Some(current)) = (cached_stamp, image_stamp(path))
            && cached != current
        {
            if let Some(old) = self.frames.remove(path) {
                self.bytes -= old.frame.rgba.len();
            }
            return None;
        }
        let entry = self.frames.get_mut(path)?;
        self.access = self.access.saturating_add(1);
        entry.access = self.access;
        Some(Arc::clone(&entry.frame))
    }

    fn insert(&mut self, path: PathBuf, frame: Arc<VideoFrame>) {
        let bytes = frame.rgba.len();
        if bytes > self.budget {
            return;
        }
        if let Some(old) = self.frames.remove(&path) {
            self.bytes -= old.frame.rgba.len();
        }
        self.evict_to(self.budget - bytes);
        self.access = self.access.saturating_add(1);
        self.frames.insert(
            path.clone(),
            CachedImage {
                frame,
                access: self.access,
                stamp: image_stamp(&path),
            },
        );
        self.bytes += bytes;
    }
}

struct FrameReaders<'a> {
    capture: &'a mut CaptureFrame<'a>,
    audio: &'a mut dyn FnMut() -> Result<Arc<ScriptAudio>, String>,
}

fn decode_with_capture(
    scene: PreviewScene,
    videos: &mut VideoCache,
    images: &mut ImageCache,
    native_canvases: &mut HashMap<(u32, u32), Arc<VideoFrame>>,
    text: &TextRasterizer,
    errors: &mut Vec<String>,
    readers: &mut FrameReaders<'_>,
) -> DecodedScene {
    // One memo table per decode request. Captured scenes are shared by pointer, so
    // a repeated capture reuses both the retained tree and its decoded result.
    let mut decoded_scenes = HashMap::new();
    let decoded = decode_shared(
        Arc::new(scene),
        videos,
        images,
        native_canvases,
        text,
        errors,
        readers,
        &mut decoded_scenes,
    );
    (*decoded).clone()
}

#[allow(clippy::too_many_arguments)]
fn decode_shared(
    scene: Arc<PreviewScene>,
    videos: &mut VideoCache,
    images: &mut ImageCache,
    native_canvases: &mut HashMap<(u32, u32), Arc<VideoFrame>>,
    text: &TextRasterizer,
    errors: &mut Vec<String>,
    readers: &mut FrameReaders<'_>,
    decoded_scenes: &mut HashMap<usize, Arc<DecodedScene>>,
) -> Arc<DecodedScene> {
    let cache_key = Arc::as_ptr(&scene) as usize;
    if let Some(cached) = decoded_scenes.get(&cache_key) {
        return Arc::clone(cached);
    }
    let scene = match Arc::try_unwrap(scene) {
        Ok(scene) => scene,
        Err(scene) => (*scene).clone(),
    };
    let mut prefix = DecodedScene {
        instance_key: scene.instance_key,
        width: scene.width,
        height: scene.height,
        camera: scene.camera,
        opaque_background: scene.opaque_background,
        layers: Vec::with_capacity(scene.layers.len()),
    };
    for source in scene.layers {
        let mut cache_key = source.render_cache_key();
        let label = source.label();
        let PreviewSource {
            clip_id,
            animation,
            content,
            timeline_layer,
            mut transform,
            blend_mode,
            crop,
            mask,
            mut effects,
        } = source;
        let mut reads_frame = false;
        let decoded = match content {
            PreviewContent::Scene { scene } => DecodedContent::Scene(decode_shared(
                scene,
                videos,
                images,
                native_canvases,
                text,
                errors,
                readers,
                decoded_scenes,
            )),
            content => {
                let mut read = || {
                    if prefix
                        .layers
                        .iter()
                        .any(|l| l.timeline_layer < timeline_layer)
                    {
                        return (readers.capture)(&prefix, timeline_layer);
                    }
                    // An empty frame is opaque black, not the preview's UI clear colour.
                    let (width, height) = (prefix.width, prefix.height);
                    if width == 0 || height == 0 || width.max(height) > MAX_SCRIPT_DIMENSION as u32
                    {
                        return Err("invalid script frame dimensions".into());
                    }
                    Ok(ScriptPixels {
                        width: width.into(),
                        height: height.into(),
                        rgba: [0, 0, 0, 255].repeat((width * height) as usize),
                    })
                };
                let mut backdrop = ScriptFrameBuffer::new(&mut read).with_audio(readers.audio);
                let result = match &content {
                    PreviewContent::Script { plan } => {
                        rasterize_script_layer(plan, text, &mut backdrop).map(Arc::new)
                    }
                    _ => decode_source(&content, videos, images, native_canvases, text),
                };
                let mut frame = match result {
                    Ok(frame) => frame,
                    Err(error) => {
                        errors.push(format!("clip #{clip_id} ({label}): {error}"));
                        continue;
                    }
                };
                reads_frame = backdrop.captured();
                let mut empty = false;
                if let Some((plan, passes)) = &animation {
                    let size = match &content {
                        PreviewContent::Shape { plan, .. } => {
                            Some((plan.width.round() as u32, plan.height.round() as u32))
                        }
                        _ => None,
                    };
                    match freya_nle_render::rasterize_animation_with_frame(
                        plan,
                        &frame,
                        size,
                        text,
                        &mut backdrop,
                    ) {
                        Ok(None) => {
                            reads_frame = backdrop.captured();
                            empty = true;
                        }
                        Ok(Some((next, delta))) if *passes <= effects.len() => {
                            reads_frame = backdrop.captured();
                            frame = Arc::new(next);
                            effects.drain(..*passes);
                            // LayerTransform adds the pivot back after rotation.
                            // ExEdit's image centre instead maps to the draw origin.
                            transform.x += delta.x - delta.pivot_x;
                            transform.y += delta.y - delta.pivot_y;
                            transform.pivot_x += delta.pivot_x;
                            transform.pivot_y += delta.pivot_y;
                            transform.z += delta.z;
                            transform.rotation_x_degrees += delta.rotation_x;
                            transform.rotation_y_degrees += delta.rotation_y;
                            transform.rotation_z_degrees += delta.rotation_z;
                            transform.scale_percent = (transform.scale_percent
                                * (delta.scale_percent / 100.0))
                                .clamp(0.0, 1.0e6);
                            transform.opacity *= delta.opacity;
                        }
                        Ok(_) => {
                            errors.push(format!("clip #{clip_id}: invalid animation pass count"))
                        }
                        Err(error) => {
                            errors.push(format!("clip #{clip_id} ({label}) animation: {error}"))
                        }
                    }
                }
                if let Some(overlay) = backdrop.into_overlay() {
                    prefix.layers.push(DecodedLayer::screen_pixels(
                        cache_key,
                        timeline_layer,
                        overlay,
                        reads_frame,
                    ));
                    // The object must follow its own writes, even when no
                    // readback was needed (e.g. direct replacement).
                    if frame.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 0) && effects.is_empty()
                    {
                        empty = true;
                    }
                }
                if empty {
                    continue;
                }
                if animation.is_some() || matches!(content, PreviewContent::Script { .. }) {
                    // A module or image can change without changing the plan or
                    // presentation time. Stamp the decode revision instead of
                    // hashing the whole RGBA payload on every frame.
                    let mut stamp = DefaultHasher::new();
                    cache_key.hash(&mut stamp);
                    frame.width.hash(&mut stamp);
                    frame.height.hash(&mut stamp);
                    frame.revision.hash(&mut stamp);
                    cache_key = stamp.finish();
                }
                DecodedContent::Frame(frame)
            }
        };
        prefix.layers.push(DecodedLayer {
            cache_key,
            reads_frame,
            screen_space: false,
            timeline_layer,
            transform,
            blend_mode,
            crop,
            mask: mask.map(|scene| {
                decode_shared(
                    scene,
                    videos,
                    images,
                    native_canvases,
                    text,
                    errors,
                    readers,
                    decoded_scenes,
                )
            }),
            effects,
            content: decoded,
        });
    }
    let decoded = Arc::new(prefix);
    decoded_scenes.insert(cache_key, Arc::clone(&decoded));
    decoded
}

fn decode_source(
    content: &PreviewContent,
    videos: &mut VideoCache,
    images: &mut ImageCache,
    native_canvases: &mut HashMap<(u32, u32), Arc<VideoFrame>>,
    text: &TextRasterizer,
) -> Result<Arc<VideoFrame>, String> {
    match content {
        PreviewContent::Media {
            path,
            kind: DecodeKind::Image,
            ..
        } => {
            if let Some(frame) = images.get(path) {
                return Ok(frame);
            }
            let frame = Arc::new(decode_image(path).map_err(|error| error.to_string())?);
            images.insert(path.clone(), Arc::clone(&frame));
            Ok(frame)
        }
        PreviewContent::Media {
            path,
            kind: DecodeKind::Video,
            playback,
        } => {
            let stamp = image_stamp(path);
            let stale = videos.get(path).is_some_and(|cached| {
                matches!((cached.stamp, stamp), (Some(cached), Some(current)) if cached != current)
            });
            if stale {
                videos.remove(path);
            }
            if !videos.contains_key(path) {
                let decoder = VideoDecoder::open(path).map_err(|error| error.to_string())?;
                videos.insert(path.clone(), CachedVideo { decoder, stamp });
            }
            let decoder = &mut videos
                .get_mut(path)
                .expect("video decoder was inserted above")
                .decoder;
            let timestamp_seconds = playback.timestamp_seconds(decoder.source_fps());
            Ok(Arc::new(
                decoder
                    .decode_at(timestamp_seconds)
                    .map_err(|error| error.to_string())?,
            ))
        }
        PreviewContent::Shape {
            plan,
            timestamp_seconds,
        } => Ok(Arc::new(
            rasterize_shape(plan, *timestamp_seconds).map_err(|error| error.to_string())?,
        )),
        PreviewContent::Text { plan } => Ok(Arc::new(
            text.rasterize(plan, 0.0)
                .map_err(|error| error.to_string())?,
        )),
        PreviewContent::Procedural {
            plan,
            timestamp_seconds,
        } => Ok(Arc::new(
            rasterize_procedural_object(plan, *timestamp_seconds)
                .map_err(|error| error.to_string())?,
        )),
        PreviewContent::Script { .. } => unreachable!("scripts need the scene prefix"),
        PreviewContent::NativeCanvas { width, height } => {
            let key = (*width, *height);
            if let Some(frame) = native_canvases.get(&key) {
                return Ok(Arc::clone(frame));
            }
            let pixel_count = usize::try_from(*width)
                .ok()
                .and_then(|width| {
                    usize::try_from(*height)
                        .ok()
                        .and_then(|height| width.checked_mul(height))
                })
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or_else(|| "native canvas dimensions are too large".to_owned())?;
            if pixel_count > 512 * 1024 * 1024 {
                return Err("native canvas dimensions are too large".to_owned());
            }
            let frame = Arc::new(VideoFrame {
                revision: freya_nle_media::next_frame_revision(),
                width: *width,
                height: *height,
                rgba: vec![0; pixel_count],
                timestamp_seconds: 0.0,
            });
            if pixel_count <= MAX_NATIVE_CANVAS_CACHE_BYTES {
                let cached_bytes = native_canvases
                    .values()
                    .map(|cached| cached.rgba.len())
                    .sum::<usize>();
                if cached_bytes.saturating_add(pixel_count) > MAX_NATIVE_CANVAS_CACHE_BYTES {
                    native_canvases.clear();
                }
                native_canvases.insert(key, Arc::clone(&frame));
            }
            Ok(frame)
        }
        PreviewContent::Scene { .. } => unreachable!("nested scenes are decoded recursively"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PreviewPlanner;
    use freya_nle_core::api::{
        RgbaColor, ShapeGradientKind, ShapeKind, TextAlignment, TextRenderPlan, TimelineState,
    };
    use serde_json::json;

    fn decode_scene(
        scene: PreviewScene,
        videos: &mut VideoCache,
        images: &mut ImageCache,
        native_canvases: &mut HashMap<(u32, u32), Arc<VideoFrame>>,
        text: &TextRasterizer,
        errors: &mut Vec<String>,
    ) -> DecodedScene {
        decode_with_capture(
            scene,
            videos,
            images,
            native_canvases,
            text,
            errors,
            &mut FrameReaders {
                capture: &mut no_capture,
                audio: &mut || Err("unexpected audio request".into()),
            },
        )
    }

    fn empty_scene() -> PreviewScene {
        PreviewScene {
            instance_key: 1,
            script_audio: None,
            width: 1,
            height: 1,
            camera: None,
            opaque_background: false,
            layers: Vec::new(),
        }
    }

    fn animation_scene(bodies: &[&str]) -> PreviewScene {
        use freya_nle_core::api::TimelineState;
        use serde_json::json;
        let mut effects = vec![
            json!({"id":"rect","params":{"sizeW":8,"sizeH":6,"color":"#ff0000"}}),
            json!({"id":"transform","params":{"x":10,"opacity":0.8}}),
        ];
        effects.extend(
            bodies.iter().map(
                |body| json!({"id":"aviutl_anm_script","params":{"scriptBody":body,"track0":5}}),
            ),
        );
        let doc = TimelineState::from_json(&serde_json::to_vec(&json!({
            "version":3, "settings":{"width":32,"height":24,"fps":30,"sampleRate":48000},
            "scenes":[{"id":1,"duration":30,"width":32,"height":24}],
            "clips":[{"id":1,"sceneId":1,"type":"rect","duration":30,"layer":0,"effects":effects}]
        })).unwrap()).unwrap().snapshot();
        let plan = crate::PreviewPlanner::new(&doc, None)
            .build(&doc, 1, 3)
            .unwrap();
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        plan.scene
    }

    fn decode_animation(scene: PreviewScene, errors: &mut Vec<String>) -> DecodedLayer {
        decode_scene(
            scene,
            &mut HashMap::new(),
            &mut ImageCache::default(),
            &mut HashMap::new(),
            &TextRasterizer::new(),
            errors,
        )
        .layers
        .remove(0)
    }

    fn write_wav(path: PathBuf, rate: u32, channels: u16, samples: &[i16]) {
        let bytes = (samples.len() * 2) as u32;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0");
        wav.extend(channels.to_le_bytes());
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * u32::from(channels) * 2).to_le_bytes());
        wav.extend((channels * 2).to_le_bytes());
        wav.extend(b"\x10\0data");
        wav.extend(bytes.to_le_bytes());
        wav.extend(samples.iter().flat_map(|x| x.to_le_bytes()));
        std::fs::write(path, wav).unwrap();
    }

    fn write_y4m(path: PathBuf) {
        let mut video = b"YUV4MPEG2 W4 H4 F10:1 Ip A1:1 C420jpeg\n".to_vec();
        for luma in [16_u8, 128, 235] {
            video.extend_from_slice(b"FRAME\n");
            video.extend(std::iter::repeat_n(luma, 16));
            video.extend(std::iter::repeat_n(128, 8));
        }
        std::fs::write(path, video).unwrap();
    }

    #[test]
    fn script_movie_frames_follow_object_time_in_objects_and_animation_steps() {
        use crate::PreviewPlanner;
        use freya_nle_core::api::TimelineState;
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        write_y4m(dir.path().join("levels.y4m"));
        let doc = TimelineState::from_json(&serde_json::to_vec(&json!({
            "version":3,"settings":{"width":32,"height":24,"fps":10,"sampleRate":48000},
            "scenes":[{"id":1,"fps":10,"duration":5,"width":32,"height":24}],
            "clips":[
                {"id":1,"sceneId":1,"type":"aviutl_script","start":1,"duration":4,"layer":0,"effects":[
                    {"id":"aviutl_script","params":{"scriptModuleDir":dir.path(),"scriptBody":
                        "local d=obj.load('movie','levels.y4m'); assert(math.abs(d-.3)<0.00001 and obj.w==4 and obj.h==4); local r,g,b,a=getpixel(0,0,'rgb'); assert(a==255); load('figure','background',r*65536+g*256+b)"}}]},
                {"id":2,"sceneId":1,"type":"rect","start":1,"duration":4,"layer":1,"effects":[
                    {"id":"rect","params":{"sizeW":2,"sizeH":2}},
                    {"id":"aviutl_anm_script","params":{"scriptModuleDir":dir.path(),"scriptBody":
                        "local d=obj.load('movie','levels.y4m'); assert(math.abs(d-.3)<0.00001 and obj.w==4 and obj.h==4); local r=getpixel(0,0,'rgb'); obj.ox=r"}}]}
            ]
        })).unwrap()).unwrap().snapshot();
        let (wake, ready) = std::sync::mpsc::channel();
        let mut worker = MediaPreview::new(Arc::new(move || {
            let _ = wake.send(());
        }));
        let mut levels = Vec::new();
        for frame in [1, 2, 3] {
            let mut planner =
                PreviewPlanner::with_media_directory(&doc, Some(dir.path().to_path_buf()));
            let planned = planner.build(&doc, 1, frame).unwrap();
            assert!(planned.warnings.is_empty(), "{:?}", planned.warnings);
            worker.request(planned.scene);
            ready
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let batch = worker.poll().unwrap();
            assert!(batch.errors.is_empty(), "{:?}", batch.errors);
            let DecodedContent::Frame(image) = &batch.scene.layers[0].content else {
                unreachable!()
            };
            let pixel = &image.rgba[..4];
            assert!(pixel[0] == pixel[1] && pixel[1] == pixel[2] && pixel[3] == 255);
            let level = image.rgba[0];
            levels.push(level);
            let other = &batch.scene.layers[1];
            assert_eq!(other.transform.x, f32::from(level));
        }
        assert!(
            levels[0] < 10 && levels[1] > 90 && levels[2] > 240,
            "source levels: {levels:?}"
        );
    }

    #[test]
    fn script_audio_files_follow_object_time_and_keep_the_source_sample_rate() {
        use freya_nle_core::api::TimelineState;
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("声音");
        std::fs::create_dir(&sub).unwrap();
        // Frame 4 at 30 fps spans [4266, 5333) in the mono file. It ends
        // five samples into the frame and must not attenuate the centre.
        let mut mono = vec![0; 4266];
        mono.extend([1, 8192, -30000, 32767, -32768]);
        write_wav(sub.join("mono.wav"), 32_000, 1, &mono);
        let mut stereo = vec![0; 3200 * 2];
        stereo.extend([0, 0, 16384, 16384, 0, 0, -16384, -16384].repeat(200));
        write_wav(dir.path().join("tone.wav"), 24_000, 2, &stereo);
        std::fs::write(
            dir.path().join("list.wav"),
            "ffconcat version 1.0\nfile tone.wav\n",
        )
        .unwrap();
        let object = r#"
            assert(obj.frame==4)
            local n,r,p=obj.getaudio(nil,[[声音\mono.wav]],'pcm')
            assert(n==1067 and r==32000 and #p==n)
            assert(p[1]==1 and p[2]==8192 and p[3]==-30000 and p[4]==32767 and p[5]==-32768)
            assert(p[6]==0 and p[n]==0)
            assert(select('#',getaudio(p,'list.wav','pcm'))==0 and p[2]==8192)
            load('figure','background',p[2])
            assert(getpixel(1,1)==8192)
        "#;
        let animation = r#"
            local n,r,b=getaudio(nil,'tone.wav','fourier')
            assert(n==1024 and r==24000 and b[513]==24576)
            local s = {}; assert(obj.getaudio(s,'tone.wav','spectrum',32)==32 and s[30]==9804)
            obj.ox=b[513]/1024
        "#;
        let doc = TimelineState::from_json(&serde_json::to_vec(&json!({
            "version":3,"settings":{"width":32,"height":24,"fps":30,"sampleRate":48000},
            "scenes":[{"id":1,"fps":30,"duration":30,"width":32,"height":24}],
            "clips":[{"id":1,"sceneId":1,"type":"aviutl_script","start":3,"duration":20,"layer":0,"effects":[
                {"id":"aviutl_script","params":{"scriptBody":object,"scriptModuleDir":dir.path()}},
                {"id":"aviutl_anm_script","params":{"scriptBody":animation,"scriptModuleDir":sub,"scriptModuleRoot":dir.path()}}]}]
        })).unwrap()).unwrap().snapshot();
        let plan = crate::PreviewPlanner::new(&doc, None)
            .build(&doc, 1, 7)
            .unwrap();
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert!(plan.scene.layers[0].animation.is_some());
        let mut errors = Vec::new();
        let scene = decode_scene(
            plan.scene,
            &mut HashMap::new(),
            &mut ImageCache::default(),
            &mut HashMap::new(),
            &TextRasterizer::new(),
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:?}");
        let layer = &scene.layers[0];
        assert_eq!(layer.transform.x, 24.);
        let DecodedContent::Frame(image) = &layer.content else {
            unreachable!()
        };
        assert_eq!(&image.rgba[..4], &[0, 32, 0, 255]);
    }

    #[test]
    fn script_audio_uses_timeline_position_volume_and_mute_across_the_scene_tree() {
        use freya_nle_core::api::TimelineState;
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        // Two stereo frames at 30 fps. Frame 0 is silent and frame 1 is a
        // quarter-rate sine. The script starts at 1, not at the sound's start.
        let mut samples = vec![0; 1600 * 2];
        samples.extend([0, 0, 16384, 16384, 0, 0, -16384, -16384].repeat(400));
        write_wav(dir.path().join("tone.wav"), 48_000, 2, &samples);
        let (wake, ready) = std::sync::mpsc::channel();
        let mut worker = MediaPreview::new(Arc::new(move || {
            let _ = wake.send(());
        }));
        for mute in [false, true, false] {
            let doc = TimelineState::from_json(&serde_json::to_vec(&json!({
                "version":3,"settings":{"width":32,"height":24,"fps":30,"sampleRate":48000},
                "scenes":[{"id":1,"fps":30,"duration":4,"width":32,"height":24},{"id":2,"fps":60,"duration":4,"width":32,"height":24}],
                "clips":[
                    {"id":1,"sceneId":1,"type":"audio","duration":3,"layer":0,"effects":[{"id":"audio","params":{"source":"tone.wav","volume":0.5,"mute":mute}}]},
                    {"id":2,"sceneId":1,"type":"aviutl_script","start":1,"duration":2,"layer":1,"effects":[
                        {"id":"aviutl_script","params":{"scriptBody":"local n,r,t=getaudio(nil,'audiobuffer','pcm'); assert(n==1600 and r==48000 and obj.frame==0); load('figure','background',t[2])"}},
                        {"id":"aviutl_anm_script","params":{"scriptBody":"local b={}; assert(obj.getaudio(b,'audiobuffer','fourier')==1024); obj.ox=b[513]/1024"}}]},
                    {"id":3,"sceneId":1,"type":"scene","start":1,"duration":2,"layer":2,"effects":[{"id":"scene","params":{"targetSceneId":2}}]},
                    {"id":4,"sceneId":2,"type":"rect","duration":4,"layer":0,"effects":[{"id":"rect","params":{"sizeW":4,"sizeH":4}},
                        {"id":"aviutl_anm_script","params":{"scriptBody":"local n,rate,p=getaudio(nil,'audiobuffer','pcm'); assert(n==1600 and rate==48000); obj.oy=p[2]/1024"}}]}
                ]
            })).unwrap()).unwrap().snapshot();
            let mut planner =
                crate::PreviewPlanner::with_media_directory(&doc, Some(dir.path().to_path_buf()));
            let planned = planner.build(&doc, 1, 1).unwrap();
            assert!(planned.warnings.is_empty(), "{:?}", planned.warnings);
            assert_eq!(
                planned.scene.script_audio.as_ref().unwrap().sources[0].path,
                dir.path().join("tone.wav")
            );
            worker.request(planned.scene);
            ready
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let batch = worker.poll().unwrap();
            assert!(batch.errors.is_empty(), "{:?}", batch.errors);
            let layers = &batch.scene.layers;
            let DecodedContent::Frame(image) = &layers[0].content else {
                unreachable!()
            };
            assert_eq!(&image.rgba[..4], &[0, if mute { 0 } else { 32 }, 0, 255]);
            assert_eq!(layers[0].transform.x, if mute { 0. } else { 12. });
            let DecodedContent::Scene(child) = &layers[1].content else {
                unreachable!()
            };
            assert_eq!(child.layers[0].transform.y, if mute { 0. } else { 8. });
        }
    }

    #[test]
    fn animation_globals_survive_interleaved_filters_and_state_only_entries() {
        let scene = animation_scene(&[
            "shared={v=obj.w}; obj.ox=1",
            "shared.v=shared.v+1; effect('Monochrome','color',0x00ff00,'preserveLuma',false)",
            "shared.v=shared.v+2; obj.ox=2",
            "shared.v=shared.v+4; obj.ox=99; error('ignore this transform')",
            "assert(getpixel(4,3)==0x00ff00); obj.oy=shared.v; putpixel(0,0,shared.v,1)",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!((layer.transform.x, layer.transform.y), (13., 15.));
        let DecodedContent::Frame(image) = layer.content else {
            unreachable!()
        };
        assert_eq!(&image.rgba[..4], &[0, 0, 15, 255]);
    }

    #[test]
    fn animation_globals_from_decoded_pixels_reach_later_transforms() {
        let scene = animation_scene(&[
            "local r=getpixel(4,3,'rgb'); red=r",
            "obj.ox=(red or 1)/5; obj.zoom=(red or 1)/255",
            "obj.effect('Monochrome','color',red or 0,'preserveLuma',false)",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            (layer.transform.x, layer.transform.scale_percent),
            (61., 100.)
        );
        let DecodedContent::Frame(image) = layer.content else {
            unreachable!()
        };
        assert_eq!(&image.rgba[..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn animation_invalid_entry_resets_globals_without_discarding_previous_pixels() {
        let oversized = " ".repeat(freya_nle_core::exo::MAX_SCRIPT_BODY_BYTES + 1);
        let scene = animation_scene(&[
            "old=1; putpixel(0,0,0xabcdef,1)",
            &oversized,
            "assert(not old); new=2; obj.ox=new",
            "assert(not old and new==2 and getpixel(0,0)==0xabcdef); obj.oy=new",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!((layer.transform.x, layer.transform.y), (12., 2.));
    }

    #[test]
    fn animation_globals_do_not_advance_twice_on_a_pixel_retry() {
        let scene = animation_scene(&[
            "shared={v=1}",
            "shared.v=shared.v+1; effect('Monochrome','color',0xff,'preserveLuma',false); \
             assert(getpixel(4,3)==0xff); obj.oy=shared.v",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(layer.transform.y, 2.);
    }

    #[test]
    fn animation_retries_reuse_completed_inputs_and_publish_writes_once() {
        let scene = animation_scene(&[
            "package.preload.counter=function() local v=0; return function() v=v+1; return v end end",
            "local next=require('counter'); assert(next()==1 and math.random(0,32766)==41); \
             pixeloption('get','frm'); saved=getpixel(0,0); pixeloption('put','frm'); putpixel(0,0,0xabcdef,1)",
            "assert(require('counter')()==2 and math.random(0,32766)==18467); \
             local _,_,t=getaudio(nil,'audiobuffer','pcm'); assert(t[1]==8192); \
             pixeloption('get','frm'); assert(getpixel(0,0)==0xabcdef and saved==0x123456); \
             putpixel(1,1,0x001122,1)",
            "assert(require('counter')()==3 and math.random(0,32766)==6334); obj.oy=getpixel(1,1)",
        ]);
        let (plan, _) = scene.layers[0].animation.as_ref().unwrap();
        let mut reads = 0;
        let mut capture = || {
            reads += 1;
            Ok(ScriptPixels {
                width: 32,
                height: 24,
                rgba: [0x12, 0x34, 0x56, 255].repeat(32 * 24),
            })
        };
        let mut mixes = 0;
        let mut audio = || {
            mixes += 1;
            Ok(Arc::new(
                ScriptAudio::from_stereo(48000, &[0.25; 8]).unwrap(),
            ))
        };
        let mut frame = ScriptFrameBuffer::new(&mut capture).with_audio(&mut audio);
        let input = VideoFrame {
            revision: freya_nle_media::next_frame_revision(),
            width: 8,
            height: 6,
            rgba: [255, 0, 0, 255].repeat(48),
            timestamp_seconds: 0.,
        };
        let (output, delta) = freya_nle_render::rasterize_animation_with_frame(
            plan,
            &input,
            None,
            &TextRasterizer::new(),
            &mut frame,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            &frame.into_overlay().unwrap().rgba[..4],
            &[0xab, 0xcd, 0xef, 255]
        );
        assert_eq!((reads, mixes), (1, 1));
        assert_eq!(&output.rgba[36..40], &[0, 0x11, 0x22, 255]);
        assert_eq!(delta.y, 0x1122 as f32);
    }

    #[test]
    fn animation_cache_includes_the_script_between_two_visual_passes() {
        let mut scene =
            animation_scene(&["effect('Monochrome')", "colour=1", "putpixel(0,0,colour,1)"]);
        let layer = &mut scene.layers[0];
        let key = layer.render_cache_key();
        let (plan, _) = layer.animation.as_mut().unwrap();
        plan.scripts[1].state_prefix[0].script.body = "colour=2".into();
        assert_ne!(key, layer.render_cache_key());
    }

    #[test]
    fn animation_pixels_observe_the_filter_stack_and_logical_shape_size() {
        let scene = animation_scene(&[
            "obj.ox=2; effect('Monochrome','color',0x00ff00,'preserveLuma',false)",
            "local w,h=getpixel(); assert(w==8 and h==6 and obj.w==8 and obj.h==6); assert(getpixel(4,3)==0x00ff00); obj.ox=getvalue('x')+obj.track0; obj.alpha=0.5; putpixel(0,0,0x123456,1)",
            "assert(getpixel(0,0)==0x123456); copypixel(7,5,0,0); obj.oy=obj.frame",
            "effect('Blur','size',2)",
        ]);
        let (animation, passes) = scene.layers[0].animation.as_ref().unwrap();
        assert_eq!((animation.scripts.len(), *passes), (3, 1));
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            (
                layer.transform.x,
                layer.transform.y,
                layer.transform.opacity
            ),
            (27.0, 3.0, 0.4)
        );
        assert!(matches!(
            layer.effects.as_slice(),
            [VisualEffect::ExEditBlur { .. }]
        ));
        let DecodedContent::Frame(frame) = layer.content else {
            unreachable!()
        };
        assert_eq!((frame.width, frame.height), (8, 6));
        assert_eq!(&frame.rgba[..4], &[0x12, 0x34, 0x56, 255]);
        assert_eq!(&frame.rgba[47 * 4..], &frame.rgba[..4]);
        assert_eq!(&frame.rgba[4..8], &[0, 255, 0, 255]);
    }

    #[test]
    fn empty_animation_objects_disappear_without_restoring_the_unfiltered_source() {
        for body in [
            "effect('镜像','界限调整',-6)",
            "effect('Clipping','left',8)",
            "effect('Resize','Y',0)",
            "copybuffer('cache:src','obj'); copybuffer('obj','cache:src'); effect('Clipping','top',6)",
            "effect('Resize','X',0); copybuffer('cache:empty','obj'); copybuffer('obj','cache:empty'); local w,h=getpixel(); assert(w==0 and h==0)",
        ] {
            let scene = animation_scene(&[body, "effect('Invert','alpha',1)"]);
            let mut errors = Vec::new();
            let result = decode_scene(
                scene,
                &mut HashMap::new(),
                &mut ImageCache::default(),
                &mut HashMap::new(),
                &TextRasterizer::new(),
                &mut errors,
            );
            assert!(errors.is_empty(), "{body}: {errors:?}");
            assert!(result.layers.is_empty(), "{body}");
        }
        let mut errors = Vec::new();
        let scene = animation_scene(&["copybuffer('obj','cache:absent')"]);
        let layer = decode_animation(scene, &mut errors);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("buffer has no image"));
        assert!(matches!(layer.content, DecodedContent::Frame(_)));
    }

    #[test]
    fn later_scripts_can_read_and_replace_an_empty_object() {
        let scene = animation_scene(&[
            "effect('Resize','X',0); assert(obj.w==0 and obj.h==0); effect('Blur','size',1); local w,h=getpixel(); assert(w==0 and h==0)",
            "local p,w,h=getpixeldata(); assert(#p==0 and w==0 and h==0 and obj.w==0 and obj.h==0); putpixel(0,0,0xff0000,1); local c,a=getpixel(0,0); assert(c==0 and a==0); load('figure','square',0x00ff00,2)",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        let DecodedContent::Frame(frame) = layer.content else {
            unreachable!()
        };
        assert_eq!((frame.width, frame.height), (4, 4));
        assert_eq!(frame.rgba.as_chunks::<4>().0[5], [0, 255, 0, 255]);
    }

    #[test]
    fn animation_image_loop_repeats_the_scrolling_object_not_the_scene() {
        let scene = animation_scene(&[
            "putpixel(1,1,0x00ff00,1); effect('图像拼贴','横向数',2,'纵向数',3,'速度X',1.5,'速度Y',-0.5); \
             assert(obj.w==16 and obj.h==18 and getpixel(13,14)==0x00ff00)",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!((layer.transform.x, layer.transform.y), (10.0, 0.0));
        let DecodedContent::Frame(frame) = layer.content else {
            unreachable!()
        };
        assert_eq!((frame.width, frame.height), (16, 18));
        for (i, pixel) in frame.rgba.as_chunks::<4>().0.iter().enumerate() {
            let green = i % 8 == 5 && i / 16 % 6 == 2;
            assert_eq!(
                *pixel,
                if green {
                    [0, 255, 0, 255]
                } else {
                    [255, 0, 0, 255]
                }
            );
        }
    }

    #[test]
    fn glow_projects_only_the_script_transform_and_returns_readable_light() {
        let scene = animation_scene(&[
            "obj.ox=5; obj.cy=1; obj.alpha=0.5; effect('发光','阈值',200); \
             assert(obj.w==32 and obj.h==24 and obj.ox==0 and obj.cy==0 and obj.alpha==1); \
             local r,g,b,a=getpixel(17,8,'rgb'); assert(r==255 and g==0 and b==0 and a==128)",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!((layer.transform.x, layer.transform.opacity), (10.0, 0.8));
        let DecodedContent::Frame(frame) = layer.content else {
            unreachable!()
        };
        assert_eq!((frame.width, frame.height), (32, 24));
        for (i, p) in frame.rgba.as_chunks::<4>().0.iter().enumerate() {
            let inside = (17..25).contains(&(i % 32)) && (8..14).contains(&(i / 32));
            assert_eq!(*p, if inside { [255, 0, 0, 128] } else { [0; 4] });
        }
    }

    #[test]
    fn radial_blur_offsets_the_pivot_and_exposes_the_expanded_alpha_to_lua() {
        let scene = animation_scene(&[
            "effect('放射模糊','范围',50,'X',2); assert(obj.w==16 and obj.h==12 and obj.cx==2 and obj.cy==0); \
             local r,g,b,a=getpixel(5,6,'rgb'); assert(r==255 and g==0 and b==0 and a==170)",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!((layer.transform.x, layer.transform.pivot_x), (8.0, 2.0));
        let DecodedContent::Frame(frame) = layer.content else {
            unreachable!()
        };
        assert_eq!((frame.width, frame.height), (16, 12));
        let pixels = frame.rgba.as_chunks::<4>().0;
        assert_eq!(pixels[6 * 16 + 14], [255, 0, 0, 85]);
        assert_eq!(pixels[6 * 16 + 15], [0; 4]);
    }

    #[test]
    fn animation_mirror_anchors_the_original_and_exposes_the_faded_copy() {
        let scene = animation_scene(&[
            "putpixel(1,4,0x00ff00,1); effect('镜像','界限调整',-1,'透明度',50,'淡化',300); assert(obj.h==10 and obj.cy==-2); local r,g,b,a=getpixel(1,5,'rgb'); assert(g==255 and a==128)",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!((layer.transform.y, layer.transform.pivot_y), (2.0, -2.0));
        let DecodedContent::Frame(frame) = layer.content else {
            unreachable!()
        };
        assert_eq!((frame.width, frame.height), (8, 10));
        let pixels = frame.rgba.as_chunks::<4>().0;
        assert_eq!(pixels[4 * 8 + 1], [0, 255, 0, 255]);
        assert_eq!(pixels[5 * 8 + 1], [0, 255, 0, 128]);
        assert_eq!(pixels[6 * 8 + 1], [255, 0, 0, 96]);
        assert_eq!(pixels[9 * 8 + 1], [0; 4]);
    }

    #[test]
    fn bevel_samples_the_decoded_object_before_the_layer_transform() {
        let scene = animation_scene(&[
            "effect('边缘斜面','宽',1,'高度',1,'角度',0); assert(obj.w==8 and obj.h==6); obj.ox=3",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(layer.transform.x, 13.0);
        let DecodedContent::Frame(frame) = layer.content else {
            unreachable!()
        };
        assert_eq!((frame.width, frame.height), (8, 6));
        let p = frame.rgba.as_chunks::<4>().0;
        assert!(p[4][1].abs_diff(128) <= 1 && p[4][2].abs_diff(128) <= 1);
        assert_eq!(p[12], [255, 0, 0, 255]);
        assert_eq!(p[44], [0, 0, 0, 255]);
    }

    #[test]
    fn border_blur_observes_the_shape_rectangle_and_supports_pixel_retries() {
        let scene = animation_scene(&[
            "effect('边缘模糊','范围',2,'横纵比',100); local r,g,b,a=getpixel(0,2,'rgb'); assert(r==255 and a==79)",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        let DecodedContent::Frame(frame) = layer.content else {
            unreachable!()
        };
        assert_eq!((frame.width, frame.height), (8, 6));
        for row in frame.rgba.as_chunks::<32>().0 {
            let alpha: Vec<_> = row.as_chunks::<4>().0.iter().map(|p| p[3]).collect();
            assert_eq!(alpha, [79, 206, 255, 255, 255, 255, 206, 79]);
        }
    }

    #[test]
    fn animation_quarter_turns_update_dimensions_and_keep_the_pivot() {
        for (turns, x, y, w, h) in [
            (-4, 1, 2, 8, 6),
            (-3, 3, 1, 6, 8),
            (-2, 6, 3, 8, 6),
            (-1, 2, 6, 6, 8),
            (0, 1, 2, 8, 6),
            (1, 3, 1, 6, 8),
            (2, 6, 3, 8, 6),
            (3, 2, 6, 6, 8),
            (4, 1, 2, 8, 6),
        ] {
            let scene = animation_scene(&[
                "putpixel(1,2,0x00ff00,1)",
                &format!(
                    "obj.cx=1.5; obj.cy=-2; effect('ローテーション','90度回転',{turns}); assert(obj.w=={w} and obj.h=={h} and obj.cx==1.5 and obj.cy==-2); assert(getpixel({x},{y})==0x00ff00)"
                ),
            ]);
            let mut errors = Vec::new();
            let layer = decode_animation(scene, &mut errors);
            assert!(errors.is_empty(), "turns={turns}: {errors:?}");
            let DecodedContent::Frame(frame) = layer.content else {
                unreachable!()
            };
            assert_eq!((frame.width, frame.height), (w, h));
            let i = ((y * w + x) * 4) as usize;
            assert_eq!(&frame.rgba[i..i + 4], &[0, 255, 0, 255]);
        }
    }

    #[test]
    fn animation_bounds_follow_the_previous_script_even_without_pixel_reads() {
        let scene = animation_scene(&[
            "effect('Resize','X',50)",
            "obj.ox=obj.w; obj.oy=obj.h; effect('斜向裁剪','角度',math.deg(math.atan(obj.h/obj.w)))",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!((layer.transform.x, layer.transform.y), (14.0, 6.0));
        let DecodedContent::Frame(frame) = layer.content else {
            unreachable!()
        };
        assert_eq!((frame.width, frame.height), (4, 6));
        // atan(6/4) truncates to 56.3 degrees. The default feather is two
        // pixels across, centred on the integer origin (2,3).
        assert_eq!(
            frame
                .rgba
                .iter()
                .skip(3)
                .step_by(4)
                .copied()
                .collect::<Vec<_>>(),
            [
                128, 251, 255, 255, 30, 181, 255, 255, 0, 74, 225, 255, 0, 4, 127, 251, 0, 0, 30,
                181, 0, 0, 0, 74
            ]
        );
    }

    #[test]
    fn animation_resize_and_crop_change_the_object_before_implicit_drawing() {
        let scene = animation_scene(&[
            "effect('裁剪遮罩','左',2,'下',2); assert(obj.w==6 and obj.h==4); effect('尺寸调整','X',50,'无插补',1)",
            "local w,h=getpixel(); assert(w==3 and h==4); putpixel(1,2,0x00ff00,1)",
            "effect('尺寸调整','X',6,'Y',8,'顶点数指定尺寸',1,'无插值',1)",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(layer.effects.is_empty());
        let DecodedContent::Frame(frame) = layer.content else {
            unreachable!()
        };
        assert_eq!((frame.width, frame.height), (6, 8));
        for (i, &pixel) in frame.rgba.as_chunks::<4>().0.iter().enumerate() {
            let green = (2..4).contains(&(i % 6)) && (4..6).contains(&(i / 6));
            assert_eq!(
                pixel,
                if green {
                    [0, 255, 0, 255]
                } else {
                    [255, 0, 0, 255]
                }
            );
        }
    }

    #[test]
    fn animation_pixels_retry_after_a_filter_and_preserve_draw_snapshots() {
        let scene = animation_scene(&[
            "effect('Monochrome','color',0x0000ff,'preserveLuma',false); assert(getpixel(4,3)==0x0000ff); draw(-5,0); putpixel(4,3,0x00ff00,1); draw(5,0)",
        ]);
        let mut errors = Vec::new();
        let layer = decode_animation(scene, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        let DecodedContent::Frame(frame) = layer.content else {
            unreachable!()
        };
        assert_eq!((frame.width, frame.height), (32, 24));
        for (x, expected) in [
            (11, [0, 0, 255, 255]),
            (16, [0, 0, 0, 0]),
            (21, [0, 255, 0, 255]),
        ] {
            let i = (12 * 32 + x) * 4;
            assert_eq!(&frame.rgba[i..i + 4], &expected);
        }
    }

    #[test]
    fn animation_pixels_roll_back_failed_writes_and_retain_baked_filters() {
        let mut errors = Vec::new();
        let scene = animation_scene(&[
            "obj.ox=2; effect('Blur','size',1)",
            "putpixel(0,0,0,1); obj.ox=99; error('stop here')",
        ]);
        let layer = decode_animation(scene, &mut errors);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("stop here"), "{errors:?}");
        assert_eq!(layer.transform.x, 12.0);
        assert_eq!(layer.effects.len(), 1);
        let original = decode_animation(animation_scene(&[]), &mut errors);
        let (DecodedContent::Frame(actual), DecodedContent::Frame(expected)) =
            (layer.content, original.content)
        else {
            unreachable!()
        };
        assert_eq!(actual, expected);
    }

    #[test]
    fn frame_writes_survive_an_empty_object_but_roll_back_on_animation_failure() {
        let write = "pixeloption('put','frm'); copypixel(2,3,3,3)";
        for (tail, success) in [
            (
                "pixeloption('get','frm'); assert(getpixel(2,3)==0xff0000); effect('Mirror','boundary',-64)",
                true,
            ),
            (
                "pixeloption('get','frm'); getpixel(1,1); error('stop after write')",
                false,
            ),
        ] {
            let mut errors = Vec::new();
            let decoded = decode_scene(
                animation_scene(&[write, tail]),
                &mut HashMap::new(),
                &mut ImageCache::default(),
                &mut HashMap::new(),
                &TextRasterizer::new(),
                &mut errors,
            );
            assert_eq!(errors.is_empty(), success, "{errors:?}");
            assert_eq!(decoded.layers.len(), 1);
            let layer = &decoded.layers[0];
            assert_eq!(layer.screen_space, success);
            if success {
                let DecodedContent::Frame(frame) = &layer.content else {
                    unreachable!()
                };
                assert_eq!(frame.rgba.as_chunks::<4>().0[3 * 32 + 2], [255, 0, 0, 255]);
            } else {
                assert!(errors[0].contains("stop after write"), "{errors:?}");
                assert_eq!(layer.transform.x, 10.);
            }
        }
    }

    #[test]
    fn frame_reads_are_lazy_and_failed_animation_reads_keep_the_source() {
        let mut scene = animation_scene(&["copybuffer('obj','frm'); assert(getpixel(0,0)==0)"]);
        let mut errors = Vec::new();
        let first = decode_animation(scene.clone(), &mut errors);
        assert!(errors.is_empty());
        let DecodedContent::Frame(frame) = first.content else {
            unreachable!()
        };
        assert_eq!(frame.rgba, [0, 0, 0, 255].repeat(32 * 24));
        scene.layers[0].timeline_layer = 1;
        let mut source = shape_source(20);
        source.timeline_layer = 0;
        scene.layers.insert(0, source);
        let mut calls = 0;
        let decoded = decode_with_capture(
            scene,
            &mut HashMap::new(),
            &mut ImageCache::default(),
            &mut HashMap::new(),
            &TextRasterizer::new(),
            &mut errors,
            &mut FrameReaders {
                audio: &mut || Err("unexpected audio request".into()),
                capture: &mut |prefix, before| {
                    assert_eq!(before, 1);
                    assert_eq!(prefix.layers.len(), 1);
                    calls += 1;
                    Err("readback failed".into())
                },
            },
        );
        assert_eq!(calls, 1);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("readback failed"), "{errors:?}");
        assert_eq!(decoded.layers.len(), 2);
        assert!(!decoded.layers[1].reads_frame);
        let DecodedContent::Frame(frame) = &decoded.layers[1].content else {
            unreachable!()
        };
        assert!(frame.rgba.as_chunks::<4>().0.contains(&[255, 0, 0, 255]));
    }

    #[test]
    #[ignore = "requires a wgpu adapter"]
    fn script_frame_reads_use_the_current_filtered_scene_before_preview_scaling() {
        use freya_nle_core::api::TimelineState;
        use serde_json::json;
        let document = TimelineState::from_json(&serde_json::to_vec(&json!({
            "version":3,"settings":{"width":32,"height":24,"fps":30,"sampleRate":48000},
            "scenes":[{"id":1,"duration":30,"width":32,"height":24}],
            "clips":[
                {"id":1,"sceneId":1,"type":"aviutl_script","duration":30,"layer":0,"effects":[
                    {"id":"aviutl_script","params":{"scriptBody":"load('figure','background',0xffffff)"}},
                    {"id":"aviutl_anm_script","params":{"scriptBody":"effect('Monochrome','color',obj.frame==0 and 0xff0000 or 0x00ff00,'preserveLuma',false)"}}]},
                {"id":2,"sceneId":1,"type":"aviutl_script","duration":30,"layer":1,"effects":[
                    {"id":"aviutl_script","params":{"scriptBody":"copybuffer('tmp','frm'); load('tmp',24,8,8,8); assert(getpixel(3,3)==(obj.frame==0 and 0xff0000 or 0x00ff00)); effect('Invert','luma',1,'chroma',1)"}}]},
                {"id":3,"sceneId":1,"type":"rect","duration":30,"layer":2,"effects":[
                    {"id":"rect","params":{"sizeW":4,"sizeH":4,"color":"#000000"}},
                    {"id":"aviutl_anm_script","params":{"scriptBody":"load('framebuffer',12,8,8,8); assert(obj.w==8 and obj.h==8); obj.ox=-10"}}]},
                {"id":4,"sceneId":1,"type":"rect","duration":30,"layer":3,"effects":[
                    {"id":"rect","params":{"sizeW":4,"sizeH":4,"color":"#0000ff"}},
                    {"id":"aviutl_anm_script","params":{"scriptBody":"pixeloption('put','frm'); for y=10,13 do for x=20,23 do copypixel(x,y,1,1) end end; obj.ox=100; obj.alpha=0"}}]},
                {"id":5,"sceneId":1,"type":"aviutl_script","duration":30,"layer":4,"effects":[
                    {"id":"aviutl_script","params":{"scriptBody":"pixeloption('get','frm'); assert(getpixel(22,12)==0x0000ff); load('framebuffer',20,10,4,4); draw(14,0)"}}]}
            ]
        })).unwrap()).unwrap().snapshot();
        let mut planner = crate::PreviewPlanner::new(&document, None);
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        let mut surface = crate::PreviewSurface::new(device, queue);
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut decoder = surface.media_preview(Arc::new(move || sender.send(()).unwrap()));
        for (time, scale) in [(0, 1.0), (1, 0.5), (0, 1.0)] {
            let plan = planner.build(&document, 1, time).unwrap();
            assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
            surface.set_render_scale(scale);
            decoder.request_fresh(plan.scene);
            receiver
                .recv_timeout(std::time::Duration::from_secs(15))
                .unwrap();
            let batch = decoder.poll().unwrap();
            assert!(batch.errors.is_empty(), "{:?}", batch.errors);
            assert_eq!(
                batch
                    .scene
                    .layers
                    .iter()
                    .map(|l| l.reads_frame)
                    .collect::<Vec<_>>(),
                [false, true, true, false, false, true]
            );
            assert!(batch.scene.layers[3].screen_space);
            surface.compose(&batch.scene, batch.generation);
            let pixels = surface.read_rgba().unwrap();
            let pixel = |x: f32| {
                pixels.as_chunks::<4>().0
                    [(12. * scale) as usize * (32. * scale) as usize + (x * scale) as usize]
            };
            let (source, changed) = if time == 0 {
                ([255, 0, 0, 255], [0, 255, 255, 255])
            } else {
                ([0, 255, 0, 255], [255, 0, 255, 255])
            };
            assert_eq!(pixel(26.), source);
            assert_eq!(pixel(16.), changed);
            assert_eq!(pixel(6.), changed);
            assert_eq!(pixel(22.), [0, 0, 255, 255]);
            assert_eq!(pixel(30.), [0, 0, 255, 255]);
        }
    }

    #[test]
    #[ignore = "requires a wgpu adapter"]
    fn script_image_and_animation_filters_match_on_gpu() {
        use crate::{PreviewPlanner, PreviewSurface};
        use freya_nle_core::api::TimelineState;
        use serde_json::json;

        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        let mut surface = PreviewSurface::new(device, queue);
        let text = TextRasterizer::new();
        let mut generation = 0;
        let mut render = |image: &str, animation: &str| {
            let document = TimelineState::from_json(&serde_json::to_vec(&json!({
                "version":3, "settings":{"width":16,"height":16,"fps":30,"sampleRate":48000},
                "scenes":[{"id":1,"duration":30,"width":16,"height":16}],
                "clips":[{"id":1,"sceneId":1,"type":"aviutl_script","duration":30,"layer":0,
                    "effects":[
                        {"id":"aviutl_script","params":{"scriptBody":format!("load('figure','circle',0x4180ba,8); {image}")}},
                        {"id":"aviutl_anm_script","params":{"scriptBody":animation}}
                    ]}]
            })).unwrap()).unwrap().snapshot();
            let mut planner = PreviewPlanner::new(&document, None);
            let plan = planner.build(&document, 1, 0).unwrap();
            assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
            assert_eq!(
                plan.scene.layers[0].effects.is_empty() && plan.scene.layers[0].animation.is_none(),
                animation.is_empty(),
                "{animation}"
            );
            let mut errors = Vec::new();
            let mut decoded = decode_scene(
                plan.scene,
                &mut HashMap::new(),
                &mut ImageCache::default(),
                &mut HashMap::new(),
                &text,
                &mut errors,
            );
            assert!(errors.is_empty(), "{errors:?}");
            // The decoded object fills 16x16. Leave a margin so an expanded
            // kernel cannot pass by clipping at the original texture bounds.
            decoded.width = 32;
            decoded.height = 32;
            generation += 1;
            surface.compose(&decoded, generation);
            surface.read_rgba().unwrap()
        };
        let original = render("", "");
        let pattern =
            "for y=0,15 do for x=0,15 do putpixel(x,y,(x*16)*65536 + (y*16)*256 + 80,1) end end";
        for (size, tile) in [(2, 0), (3, 1), (7, 1), (12, 0), (2000, 1)] {
            let filter = format!("effect('马赛克','大小',{size},'瓷砖风格',{tile})");
            let gpu = render(pattern, &filter);
            let cpu = render(&format!("{pattern}; {filter}"), "");
            assert_eq!(gpu, cpu, "mosaic size={size}, tile={tile}");
        }
        let ring = render(
            "for y=0,15 do for x=0,15 do putpixel(x,y,0xff0000,1) end end",
            "effect('极坐标变换','中心径',2); assert(obj.w==24 and obj.h==24); local _,a=getpixel(12,12); assert(a==0)",
        );
        let red = |x: usize| ring[(16 * 32 + x) * 4];
        assert_eq!([red(16), red(18), red(26), red(28)], [4, 255, 255, 4]);
        assert!(red(17).abs_diff(130) <= 1);
        let rays = render(
            "for y=0,15 do for x=0,15 do putpixel(x,y,0xff0000,1) end end",
            "effect('放射模糊','范围',50,'X',4); assert(obj.w==32 and obj.h==32 and obj.cx==4)",
        );
        let red = |x: usize| rays[(16 * 32 + x) * 4];
        // Source columns 0..15 still land at 8..23 despite 12/4 padding.
        assert_eq!([red(8), red(23), red(26)], [255, 255, 4]);
        assert!(red(7).abs_diff(214) <= 1 && red(24).abs_diff(171) <= 1);
        let spot =
            "for y=0,15 do for x=0,15 do putpixel(x,y,0,0) end end; putpixel(8,8,0xffffff,1)";
        let mosaic = "effect('马赛克','大小',8)";
        let block = render(spot, mosaic);
        assert_eq!(block, render(&format!("{spot}; {mosaic}"), ""));
        let red = |x: usize| block[(16 * 32 + x) * 4];
        assert!(red(16) > red(15));
        assert_eq!(red(16), red(23));
        let glow = "effect('发光','固定大小',1,'扩散度',10,'阈值',0,'扩散速度',10)";
        let lit = render(spot, glow);
        assert_eq!(lit, render(&format!("{spot}; {glow}"), ""));
        let red = |x: usize| lit[(16 * 32 + x) * 4];
        assert_eq!(red(16), 255);
        assert!(red(16) > red(15) && red(15) > red(12) && red(12) > red(8) && red(8) > red(7));
        let painted = render(
            "",
            "assert(RGB(RGB(getpixel(8,8)))==0x4180ba); putpixel(8,8,HSV(360,100,100),1)",
        );
        let center = (16 * 32 + 16) * 4;
        assert_eq!(&painted[center..center + 4], &[255, 0, 0, 255]);
        assert_eq!(render("", ""), original);
        let tiled = render(
            "putpixel(3,4,0xff0000,1)",
            "effect('Image loop','countX',2,'countY',2)",
        );
        for (x, y) in [(3, 4), (19, 4), (3, 20), (19, 20)] {
            let i = (y * 32 + x) * 4;
            assert_eq!(&tiled[i..i + 4], &[255, 0, 0, 255]);
        }
        let mirrored = render("putpixel(3,4,0xff0000,1)", "effect('镜像','界限调整',-8)");
        for y in [12, 19] {
            let i = (y * 32 + 11) * 4;
            assert_eq!(&mirrored[i..i + 4], &[255, 0, 0, 255]);
        }
        // The same calls on the CPU sprite and on the layer must see the
        // filtered object, not the result of blending previous draws.
        for mode in 0..=9 {
            let body = format!(
                "draw(); effect('反转','亮度反转',1); setoption('blend',{mode}); draw(0,0,0,1,0.5); effect('反转','色相反转',1); draw(0,0,0,1,0.25)"
            );
            let cpu = render(&body, "");
            let gpu = render("", &body);
            let center = (16 * 32 + 16) * 4;
            assert_ne!(gpu[center..center + 3], original[center..center + 3]);
            for i in center..center + 4 {
                assert!(
                    cpu[i].abs_diff(gpu[i]) <= 2,
                    "blend {mode}: byte {i}, CPU {}, GPU {}",
                    cpu[i],
                    gpu[i]
                );
            }
        }
        let flare = "draw(); effect('单色化','color',0x0000ff,'亮度保持',false); effect('模糊','范围',4,'长宽比',100,'发光强度',60); setoption('blend',1); draw()";
        let combined = render("", flare);
        let mid = (16 * 32 + 16) * 4;
        assert_eq!(combined[mid], original[mid]);
        assert!(combined[mid + 2] > original[mid + 2]);
        assert!(combined[mid - 9 * 4 + 2] > original[mid - 9 * 4 + 2]);
        // Optional external package: execute the actual script bodies.
        if let Some(root) = std::env::var_os("AVIUTL_SAMPLES") {
            use freya_nle_core::exo::{ScriptFile, ScriptFormat, TextEncoding};
            let solid = "for y=0,15 do for x=0,15 do putpixel(x,y,0xff0000,1) end end";
            let diagonal = std::path::Path::new(&root).join("script/[Aodaruma]/对角线裁剪.anm");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(diagonal).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let diagonal = format!(
                "obj.track0=0; obj.track1=0; obj.track2=0; obj.track3=0; local twoang,reva=0,0;\n{}",
                script.entries[0].source(&source).unwrap()
            );
            let clipped = render(solid, &diagonal);
            assert_eq!(clipped, render(&format!("{solid}; {diagonal}"), ""));
            let red = |x: usize, y: usize| clipped[(y * 32 + x) * 4];
            // The adjacent diagonals are only 1/sqrt(2) pixels from the cut,
            // inside the default feather. The preview background is red=4.
            assert_eq!(
                [red(19, 12), red(12, 19), red(12, 13), red(19, 18)],
                [255, 4, 17, 242]
            );
            let edges = std::path::Path::new(&root).join("script/[ティム]/提取彩色边缘.anm");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(edges).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let mut contour = |alpha| {
                let body = format!(
                    "obj.track0=0; obj.track1=0; obj.track2=100; obj.track3=1; local Edchk,orichk,pow,sh,blur={alpha},0,100,10,2;\n{}",
                    script.entries[0].source(&source).unwrap()
                );
                render(
                    "for y=0,15 do for x=0,15 do putpixel(x,y,x<8 and 0xff0000 or 0x00ff00,1) end end",
                    &body,
                )
            };
            let luminance = contour(0);
            let opacity = contour(1);
            let rgb = |frame: &[u8], x: usize| frame.as_chunks::<4>().0[16 * 32 + x];
            // Only the luminance branch should find an edge in opaque RGB.
            assert_eq!(rgb(&luminance, 15), [255, 0, 0, 255]);
            assert_eq!(rgb(&luminance, 16), [0, 255, 0, 255]);
            assert_eq!(rgb(&luminance, 10), rgb(&luminance, 0));
            assert_eq!(rgb(&opacity, 15), rgb(&opacity, 0));
            assert_eq!(rgb(&opacity, 16), rgb(&opacity, 0));
            let vhs = std::path::Path::new(&root).join("script/杂项/VHS风.anm");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(vhs).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            // On a 16-pixel scene the 31-tap blur averages the entire noise
            // row. Use the preset's maximum noise track to pass the luma key.
            let mut tape = |strength, noise| {
                let body = format!(
                    "obj.track0=40; obj.track1={strength}; obj.track2=3; obj.track3=500; obj.check0={noise};\n{}",
                    script.entries[0].source(&source).unwrap()
                );
                render(
                    "for y=0,15 do for x=0,15 do putpixel(x,y,x<8 and 0x606060 or 0xa0a0a0,1) end end",
                    &body,
                )
            };
            let soft = tape(0, false);
            let sharp = tape(90, false);
            // Compare both sides of the grey step after blur and RGB split.
            let red = |frame: &[u8], x: usize| frame[(16 * 32 + x) * 4];
            assert!(red(&sharp, 12) < red(&soft, 12));
            assert!(red(&sharp, 19) > red(&soft, 19));
            let grainy = tape(90, true);
            assert!(sharp != grainy);
            assert!(grainy == tape(90, true));
            for (name, kind) in [("MaskingSlider", 1), ("遮罩滑动-beta", 2)] {
                let path =
                    std::path::Path::new(&root).join(format!("script/[Aodaruma]/{name}.anm"));
                let (script, source) = ScriptFile::parse_with_classic_encoding(
                    &std::fs::read(path).unwrap(),
                    ScriptFormat::Classic,
                    Some(TextEncoding::Gbk),
                );
                let body = format!(
                    "obj.track0=2; obj.track1=6; obj.track2={kind};\n{}",
                    script.entries[0].source(&source).unwrap()
                );
                let frame = render(solid, &body);
                let red = |x: usize, y: usize| frame[(32 * y + x) * 4];
                // A zero-size inverted mask preserves the centre. The outer
                // band restores the cached image, not the previous selection.
                assert!(red(16, 16) > 150, "{name}");
                assert!(red(19, 16) > 150, "{name}");
                assert_eq!(red(10, 10), if kind == 1 { 4 } else { 255 });
                assert_eq!(red(9, 16), 4);
            }
            let objects = std::path::Path::new(&root).join("script/[白水]/@白水物件.obj");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(objects).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let button = script.entries.iter().find(|e| e.name == "按钮").unwrap();
            let mut render_button = |light_y| {
                let body = format!(
                    "obj.track0=14; obj.track1=75; obj.track2={light_y}; local color,figure,light_b,edge_s,edge_b=0x00aeef,'圆',1,1,10;\n{}",
                    button.source(&source).unwrap()
                );
                render(&body, "")
            };
            // Only the upper highlight moves with the squeezed circular mask.
            let lit = render_button(0);
            let dim = render_button(65);
            let top = (12 * 32 + 16) * 4;
            let bottom = (20 * 32 + 16) * 4;
            assert!(lit[top] > dim[top]);
            assert_eq!(lit[bottom..bottom + 4], dim[bottom..bottom + 4]);
            assert_ne!(lit[bottom..bottom + 4], lit[..4]);
            let noise = script
                .entries
                .iter()
                .find(|e| e.name == "彩色噪波")
                .unwrap();
            let body = format!(
                "obj.track0=16; obj.track1=16; obj.track2=0; obj.track3=0; obj.check0=false;\n{}\nassert(obj.w==16 and obj.h==16)",
                noise.source(&source).unwrap()
            );
            let grain = render(&body, "");
            // RGB split takes R, G, B from noise rows +50, -50, 0.
            let pixel = |x: usize, y: usize| grain.as_chunks::<4>().0[y * 32 + x];
            assert_eq!(pixel(16, 16), [117, 131, 212, 255]);
            assert_eq!(pixel(17, 16), [150, 19, 2, 255]);
            assert_eq!(pixel(16, 17), [241, 97, 33, 255]);
            assert_eq!(render(&body, ""), grain);
            let legacy = std::path::Path::new(&root).join("script/过时效果/@自定义物件.obj");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(legacy).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let film = script.entries.iter().find(|e| e.name == "老电影").unwrap();
            // A neutral tint lets us check the old brightness switch across
            // the whole tempbuffer, including the vignette and grain.
            let mut old_film = |invert| {
                let body = format!(
                    "obj.track0=30; obj.track1=100; obj.track2=25; obj.track3=100; local color,ncolor,as,ed,ha=0x666666,0,1,1,{invert};\n{}",
                    film.source(&source).unwrap()
                );
                render(&body, "")
            };
            let positive = old_film(0);
            let negative = old_film(1);
            let mut range = (255, 0);
            for y in 8..24 {
                for x in 8..24 {
                    let i = (y * 32 + x) * 4;
                    range = (range.0.min(positive[i]), range.1.max(positive[i]));
                    assert_eq!(positive[i] as u16 + negative[i] as u16, 255);
                    assert_eq!(positive[i + 3], 255);
                }
            }
            assert!(range.1 - range.0 > 30);
            let bars = std::path::Path::new(&root).join("script/过时效果/@过时物件.obj");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(bars).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let bar = script
                .entries
                .iter()
                .find(|e| e.name == "FI进度条2")
                .unwrap();
            let body = format!(
                "obj.track0=4; obj.track1=10; obj.track2=2; local wcolor=0x555555;\n{}",
                bar.source(&source).unwrap()
            );
            let frame = render(&body, "");
            let red = |x: usize, y: usize| frame[(32 * y + x) * 4];
            // Only the first (14 x 8) rectangle receives the bevel.
            assert!(red(16, 12) > red(16, 13) && red(16, 13) > 85);
            assert!(red(16, 18) < 85 && red(16, 19) < red(16, 18));
            assert_eq!(red(16, 11), red(0, 0));
            assert_eq!(red(16, 16), 0);
            for name in ["平滑描边", "滑边", "光彩", "内描边"] {
                let folder = if name == "内描边" {
                    "杂项"
                } else {
                    "[Kaisatsu]"
                };
                let path = std::path::Path::new(&root).join(format!("script/{folder}/{name}.anm"));
                let (script, source) = ScriptFile::parse_with_classic_encoding(
                    &std::fs::read(path).unwrap(),
                    ScriptFormat::Classic,
                    Some(TextEncoding::Gbk),
                );
                let body = format!(
                    "obj.track0=5; obj.track1=5; obj.track2=2; obj.track3=0; obj.check0=false; local color,huchi_clip,nameraka,opt=0x00ff00,0,0,1;\n{}",
                    script.entries[0].source(&source).unwrap()
                );
                let frame = render(solid, &body);
                let pixel = |x: usize| frame.as_chunks::<4>().0[16 * 32 + x];
                assert_eq!(pixel(16), [255, 0, 0, 255], "{name}");
                if name == "内描边" {
                    assert_eq!(pixel(7), pixel(0));
                    assert_eq!(pixel(9), [0, 255, 0, 255]);
                } else {
                    assert_eq!(pixel(8), [255, 0, 0, 255], "{name}");
                    assert_eq!(pixel(6), [0, 255, 0, 255], "{name}");
                    assert!(pixel(3)[1] > pixel(1)[1], "{name}");
                }
            }
            let presets = std::path::Path::new(&root).join("script/基础预设/@动画效果1.anm");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(presets).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            for name in ["光栅", "随机光栅"] {
                let entry = script.entries.iter().find(|e| e.name == name).unwrap();
                let body = format!(
                    "obj.track0=12; obj.track1=12; obj.track2=0; obj.track3=0; local dir0,dir1,h,iro,ty=1,0,8,0,0;\n{}\nassert(obj.w==30 and obj.h==16)",
                    entry.source(&source).unwrap()
                );
                let frame = render(solid, &body);
                let red = |x: usize, y: usize| frame[(32 * (y + 8) + x) * 4];
                if name == "光栅" {
                    // The two crests shift the source left five and right four.
                    assert_eq!(
                        [red(2, 2), red(3, 2), red(26, 6), red(27, 6)],
                        [4, 255, 255, 255]
                    );
                    assert_eq!(red(28, 6), 4);
                } else {
                    // Only one neighbour shifts: the leading edge is half covered.
                    assert_eq!([red(6, 4), red(8, 4)], [4, 255]);
                    assert!(red(7, 4).abs_diff(130) <= 1);
                }
            }
            let masks = std::path::Path::new(&root).join("script/[白水]/@白水动画.anm");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(masks).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let entry = script
                .entries
                .iter()
                .find(|e| e.name == "反转斜向裁剪")
                .unwrap();
            let mask = format!(
                "obj.track0=2; obj.track1=0; obj.track2=90; obj.track3=0; local isRandom,isDialogSetting=0,0;\n{}",
                entry.source(&source).unwrap()
            );
            let quadrants = render("", &mask);
            // Two perpendicular black/white steps, difference, then alpha
            // subtraction retain just the two quadrants where the steps differ.
            for (x, y, keep) in [
                (13, 13, true),
                (18, 13, false),
                (13, 18, false),
                (18, 18, true),
            ] {
                let i = (y * 32 + x) * 4;
                assert_eq!(quadrants[i], if keep { original[i] } else { original[0] });
            }
            let wheels = std::path::Path::new(&root).join("script/过时效果/@自定义物件.obj");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(wheels).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            for name in ["彩虹轮", "彩虹轮2"] {
                let entry = script.entries.iter().find(|e| e.name == name).unwrap();
                let body = format!(
                    "obj.track0=4; obj.track1=6; obj.track2=30;\n{}\nassert(obj.w==22 and obj.h==22)",
                    entry.source(&source).unwrap()
                );
                let wheel = render(&body, "");
                let rgb = |x: usize, y: usize| &wheel[(y * 32 + x) * 4..(y * 32 + x) * 4 + 3];
                assert_eq!(rgb(16, 16), rgb(0, 0));
                // The inscribed square leaves the wrap seam at the top
                // transparent. Its centre maps to the opposite side.
                assert_eq!(rgb(16, 10), rgb(0, 0));
                assert!(rgb(16, 22).iter().any(|&c| c > 128), "{name}");
                assert_ne!(rgb(16, 22), rgb(16, 23));
            }
            let rounded = std::path::Path::new(&root).join("script/杂项/圆角化.anm");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(rounded).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let body = format!(
                "obj.track0=10; obj.check0=false;\n{}",
                script.entries[0].source(&source).unwrap()
            );
            // Fill the entire 16x16 input so the corners and edge locations
            // don't depend on the inscribed square's antialiasing.
            let frame = render(solid, &body);
            let red = |x: usize, y: usize| frame[(32 * y + x) * 4];
            assert_eq!(red(16, 16), 255);
            assert!(red(8, 8) < 10);
            // A 5-wide box covers 3, then 4, then 5 opaque pixels. After
            // contrast and compositing over the dark background: 54, 155, 255.
            assert!(red(8, 16).abs_diff(54) <= 1);
            assert!(red(9, 16).abs_diff(155) <= 1);
            assert_eq!(red(10, 16), 255);
            let colors = std::path::Path::new(&root).join("script/文字效果/@TA交替运动.anm");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(colors).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let entry = script
                .entries
                .iter()
                .find(|e| e.name == "TA交替颜色")
                .unwrap();
            for (reverse, rgb) in [(false, [255, 128, 33, 255]), (true, [0, 255, 0, 255])] {
                let body = format!(
                    "obj.track0=1; obj.check0={reverse}; local col1,col2='0xff8021','0x00ff00';\n{}",
                    entry.source(&source).unwrap()
                );
                for frame in [render("", &body), render(&body, "")] {
                    assert_eq!(&frame[center..center + 4], &rgb);
                }
            }
            let wheel = std::path::Path::new(&root).join("script/[ティム]/色轮.obj");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(wheel).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let body = format!(
                "obj.track0=8; obj.track1=100; obj.track2=100; obj.track3=50; local spN,wp=12,0;\n{}",
                script.entries[0].source(&source).unwrap()
            );
            let wheel = render(&body, "");
            let at = |x: usize, y: usize| wheel.as_chunks::<4>().0[y * 32 + x];
            // Sectors 12, 4 and 8 are centred at 150°, 30° and -90°
            // measured from +Y. Sectors 0 and 1 overlap in this script.
            assert_eq!(at(18, 10), [255, 0, 0, 255]);
            assert_eq!(at(18, 21), [0, 255, 0, 255]);
            assert_eq!(at(9, 16), [0, 0, 255, 255]);
            let plaid = std::path::Path::new(&root).join("script/过时效果/@自定义物件.obj");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(plaid).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let entry = script
                .entries
                .iter()
                .find(|entry| entry.name == "格子花呢")
                .unwrap();
            let body = format!(
                "obj.track0=2; obj.track1=2; local col0,col1=0x8080ff,0xffffff;\n{}\nassert(obj.w==208 and obj.h==208); obj.zoom=1/13",
                entry.source(&source).unwrap()
            );
            let plaid = render(&body, "");
            let pixel = |x: usize, y: usize| plaid.as_chunks::<4>().0[(y + 8) * 32 + x + 8];
            for y in 0..8 {
                for x in 0..8 {
                    assert_eq!(pixel(x, y), pixel(x + 8, y));
                    assert_eq!(pixel(x, y), pixel(x, y + 8));
                }
            }
            assert!(pixel(2, 5)[0] > pixel(6, 1)[0]);
            let tiles = std::path::Path::new(&root).join("script/[Auls]/@Auls动画效果.anm");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(tiles).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let flip = script
                .entries
                .iter()
                .find(|entry| entry.name == "分割反转")
                .unwrap();
            let body = format!(
                "obj.track0=2; obj.track1=2; local h_rev,v_rev=1,0;\n{}",
                flip.source(&source).unwrap()
            );
            let flipped = render("putpixel(2,5,0xff0000,1)", &body);
            let red = |x: usize| flipped[((8 + 5) * 32 + 8 + x) * 4];
            assert_eq!(red(5), 255);
            assert!(red(2) < 100);
            let expand = script
                .entries
                .iter()
                .find(|entry| entry.name == "裁剪&区域扩展")
                .unwrap();
            for (change_center, x) in [(false, 8usize), (true, 10)] {
                let body = format!(
                    "obj.track0=0; obj.track1=0; obj.track2=2; obj.track3=-2; obj.check0={change_center}; local draw=1;\n{}",
                    expand.source(&source).unwrap()
                );
                let frame = render("putpixel(0,5,0xff0000,1)", &body);
                let red = |x: usize| frame[(13 * 32 + x) * 4];
                assert_eq!(red(x - 2), 255);
                assert_eq!(red(x), 255);
                assert!(red(x + 1) < 100);
            }
            let mosaic = script
                .entries
                .iter()
                .find(|entry| entry.name == "块数指定马赛克")
                .unwrap();
            let body = format!(
                "obj.track0=2; obj.track1=2; obj.check0=true;\n{}",
                mosaic.source(&source).unwrap()
            );
            let blocks = render(
                "for y=0,7 do for x=0,7 do putpixel(x,y,0xff0000,1) end end",
                &body,
            );
            let channel = |x: usize, y: usize| blocks[((8 + y) * 32 + 8 + x) * 4];
            assert_eq!(channel(0, 0), channel(7, 7));
            assert!(channel(7, 7) > channel(8, 7));
            // The vertical mode rotates the object, samples it in strips on a
            // wider tempbuffer and rotates it back. The left strip moves down.
            let raster = std::path::Path::new(&root).join("script/[ティム]/块光栅.anm");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(raster).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let body = format!(
                "obj.track0=8; obj.track1=2; obj.track2=32; obj.track3=0; obj.check0=true;\n{}",
                script.entries[0].source(&source).unwrap()
            );
            let shifted = render("putpixel(2,5,0xff0000,1)", &body);
            let red = |y: usize| shifted[((8 + y) * 32 + 10) * 4];
            assert_eq!(red(7), 255);
            assert!(red(5) < 100);
            let arrow = std::path::Path::new(&root).join("script/基础预设/环状箭头.anm");
            let (script, source) = ScriptFile::parse_with_classic_encoding(
                &std::fs::read(arrow).unwrap(),
                ScriptFormat::Classic,
                Some(TextEncoding::Gbk),
            );
            let body = format!(
                "obj.track0=12; obj.track1=2; obj.track2=4; obj.track3=260; local col,fig,jgh,syh,cc,siri=0xffff00,'三角形',0,0,0,0;\n{}",
                script.entries[0].source(&source).unwrap()
            );
            let arrow = render("", &body);
            assert!(
                arrow
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| p[0] > 200 && p[1] > 200 && p[2] == 0)
            );
            for name in [
                "MBL flare风",
                "MBL flare风 ver2",
                "MBL flare风 ver3",
                "MBL flare风 ver3纵",
                "MBL flare ver3",
            ] {
                let path = std::path::Path::new(&root)
                    .join("script/杂项")
                    .join(format!("{name}.anm"));
                let bytes = std::fs::read(path).unwrap();
                let (script, source) = ScriptFile::parse_with_classic_encoding(
                    &bytes,
                    ScriptFormat::Classic,
                    Some(TextEncoding::Gbk),
                );
                let entry = &script.entries[0];
                let body = format!(
                    "obj.track0=4000;obj.track1=4;obj.track2=50;color=0x0000ff;\n{}",
                    entry.source(&source).unwrap()
                );
                let result = render("", &body);
                assert!(result[mid + 2] > original[mid + 2], "{name}");
                assert_eq!(render("", &body), result, "{name}");
            }
        }
        assert_eq!(render("", "effect('RGB分离','偏移度',0)"), original);
        let halo = render("", "effect('方向模糊','范围',3,'角度',90)");
        let outside = (16 * 32 + 7) * 4;
        assert!(halo[outside] > original[outside]);
        let fixed = render("", "effect('方向模糊','范围',3,'角度',90,'固定大小',1)");
        assert_eq!(fixed[outside], original[outside]);
        let split = render("", "effect('RGB分离','偏移度',3,'角度',90,'type',1)");
        assert_eq!(
            render(
                "",
                "effect('RGB分离','偏移度','3','角度','90','type',1,'',0)"
            ),
            split
        );
        assert!(split[outside + 2] > original[outside + 2]);
        let above = (7 * 32 + 16) * 4;
        assert_eq!(split[above + 2], original[above + 2]);
        let wide = render("", "effect('模糊','范围',4,'长宽比',100)");
        assert!(wide[outside] > original[outside]);
        assert_eq!(wide[above], original[above]);
        assert_eq!(
            render("", "effect('模糊','范围',0,'发光强度',60)"),
            original
        );
        for body in [
            "effect('单色化','color',0x806040)",
            "effect('単色化','色',0xff8021,'強さ',37.5)",
            "effect('Monochrome','color',0x00ff00,'preserveLuma',false)",
            "effect('模糊','范围',4,'长宽比',100)",
            "effect('ぼかし','範囲',5,'縦横比',-100,'サイズ固定',1,'発光強度',60)",
            "effect('模糊','范围',5,'长宽比',23.4);effect('方向模糊','范围',2,'角度',0)",
            "effect('渐变','color',0,'color2',0xffffff,'宽',12);effect('模糊','范围',4,'发光强度',60)",
            "effect('RGB分离','偏移度',4,'角度',0,'type',0)",
            "effect('RGB分离','偏移度',3,'角度',90,'type',1)",
            "effect('RGB分离','偏移度',4,'角度',-35,'type',2,'强度',55)",
            "effect('色ずれ','ずれ幅',2,'角度',90,'type',3)",
            "effect('方向模糊','范围',3,'角度',45);effect('RGB分离','偏移度',4,'角度',45,'type',4)",
            "effect('RGB分离','偏移度',4,'角度',-90,'type',5,'强度',60);effect('方向模糊','范围',2,'角度',0)",
            "effect('方向模糊','范围',3,'角度',0)",
            "effect('方向模糊','范围',6,'角度',90)",
            "effect('方向ブラー','範囲',3,'角度',-28,'サイズ固定',1)",
            "effect('渐变','color',0,'color2',0xffffff,'宽',10); effect('方向模糊','范围',2,'角度',30); effect('方向模糊','范围',3,'角度',120); effect('反转','上下翻转',1)",
            "effect('亮度键')",
            "effect('ルミナンスキー','基準輝度',0,'ぼかし',4096,'type',1)",
            "effect('渐变','color',0,'color2',0xffffff,'宽',12); effect('亮度键','type',2,'模糊',2000)",
            "effect('渐变','color',0,'color2',0xffffff,'宽',12); effect('亮度键','type',3,'模糊',640)",
            "effect('色调修正','色相',-72.3,'色度',130,'发光度',80,'对比度',120,'亮度',110)",
            "effect('色調補正','明るさ',43,'飽和する',1)",
            "effect('Color correction','saturation',0)",
            "effect('渐变','color',0xff0000,'color2',0x0000ff,'宽',9,'中心X',1,'角度',-30)",
            "effect('渐变','color',0xffff00,'no_color2',1,'宽',7,'type',1,'强度',70,'blend',5)",
            "effect('渐变','color',0x202020,'color2',0xffffff,'宽',9,'blend',8)",
            "effect('渐变','color',0xff0000,'color2',0x0044aa,'宽',9,'blend',9)",
            "effect('渐变','color',0xff0000,'color2',0x0044aa,'宽',9,'blend',10)",
            "effect('渐变','color',0x1000ff,'color2',0xffffff,'宽',7,'强度',30,'blend',11,'type',1)",
            "effect('渐变','color',0xff0000,'color2',0x0044aa,'宽',9,'blend',12)",
            "effect('渐变','no_color',1,'color2',0x00ff00,'宽',0,'角度',-90); effect('反转','左右翻转',1)",
            "effect('斜向裁剪','角度',45,'模糊',3,'宽',-4)",
            "effect('斜向裁剪','角度',-36.89,'中心X',2.5,'宽',6,'模糊',0)",
            "effect('斜向裁剪','角度',90,'中心Y',0/0)",
            "effect('斜向裁剪','角度',333.43,'模糊',2000,'中心Y',723)",
            "effect('斜向裁剪','角度',180); effect('斜向裁剪','角度',90)",
        ] {
            let cpu = render(body, "");
            let gpu = render("", body);
            assert!(cpu != original, "no change: {body}");
            // The CPU path has already drawn into a 16x16 canvas, so only
            // compare the common region. The halo is checked separately.
            let (index, error) = cpu
                .iter()
                .zip(&gpu)
                .enumerate()
                .filter(|(i, _)| (8..24).contains(&(i / 4 % 32)) && (8..24).contains(&(i / 128)))
                .map(|(i, (a, b))| (i, a.abs_diff(*b)))
                .max_by_key(|&(_, error)| error)
                .unwrap();
            assert!(
                error <= 2,
                "{body}: byte {index}, CPU {}, GPU {}",
                cpu[index],
                gpu[index]
            );
        }
    }

    #[test]
    fn a_script_layer_decodes_to_its_draws_and_reports_its_script_by_name() {
        let scene = PreviewScene {
            instance_key: 1,
            script_audio: None,
            width: 100,
            height: 100,
            camera: None,
            opaque_background: false,
            layers: vec![PreviewSource {
                clip_id: 3,
                animation: None,
                content: PreviewContent::Script {
                    plan: Box::new(ScriptRenderPlan {
                        options: Default::default(),
                        saving: false,
                        script_name: "uf_test".to_owned(),
                        body: "obj.load(\"figure\",\"円\",0xff0000,30)\nlocal d,w=getpixeldata(); d[(30*w+30)*4+2]=255; putpixeldata(d)\nobj.ox = offset"
                            .to_owned(),
                        tracks: Vec::new(),
                        checks: Vec::new(),
                        param: None,
                        dialog: Some("offset=10".to_owned()),
                        base: Some(freya_nle_core::api::ScriptBaseValues {
                            zoom: 100.0,
                            ..freya_nle_core::api::ScriptBaseValues::default()
                        }),
                        camera: None,
                        pixels: None,
                        module_dir: None,
                        module_root: None,
                        module_code_page: None,
                        screen: (100, 100),
                        fps: 30.0,
                        layer: 1,
                        object_id: 3,
                        frame: 0,
                        totalframe: 30,
                    }),
                },
                timeline_layer: 1,
                transform: LayerTransform::default(),
                blend_mode: BlendMode::default(),
                crop: LayerCrop::default(),
                mask: None,
                effects: Vec::new(),
            }],
        };
        let mut videos = HashMap::new();
        let mut images = ImageCache::default();
        let mut native_canvases = HashMap::new();
        let text = TextRasterizer::new();
        let mut errors = Vec::new();
        let mut oversized = scene.clone();
        let PreviewContent::Script { plan } = &mut oversized.layers[0].content else {
            unreachable!()
        };
        plan.screen = (10000, 500);
        let invalid = decode_scene(
            oversized,
            &mut videos,
            &mut images,
            &mut native_canvases,
            &text,
            &mut errors,
        );
        assert!(invalid.layers.is_empty());
        assert!(errors.pop().unwrap().contains("canvas dimensions"));

        let mut external = scene.clone();
        let PreviewContent::Script { plan } = &mut external.layers[0].content else {
            unreachable!()
        };
        plan.body = "local data = getpixeldata(); putpixeldata(data)".into();
        plan.pixels = Some(freya_nle_core::exo::ScriptPixels {
            width: 2,
            height: 2,
            rgba: vec![255; 16],
        });
        let mut replaced = external.clone();
        let PreviewContent::Script { plan } = &mut replaced.layers[0].content else {
            unreachable!()
        };
        plan.pixels.as_mut().unwrap().rgba[0] = 0;
        assert_eq!(
            external.layers[0].render_cache_key(),
            replaced.layers[0].render_cache_key()
        );
        let mut decode_key = |scene| {
            decode_scene(
                scene,
                &mut videos,
                &mut images,
                &mut native_canvases,
                &text,
                &mut errors,
            )
            .layers[0]
                .cache_key
        };
        assert_ne!(decode_key(external), decode_key(replaced));
        let mut filtered = scene.clone();
        let PreviewContent::Script { plan } = &mut filtered.layers[0].content else {
            unreachable!()
        };
        plan.body = "load('figure','circle',0xff0000,8); effect('单色化','颜色',0x00ff00,'保持亮度',0); draw()".into();
        let green = decode_scene(
            filtered,
            &mut videos,
            &mut images,
            &mut native_canvases,
            &text,
            &mut errors,
        );
        let DecodedContent::Frame(frame) = &green.layers[0].content else {
            panic!("filtered script should produce pixels");
        };
        let center = (50 * 100 + 50) * 4;
        assert_eq!(&frame.rgba[center..center + 4], &[0, 255, 0, 255]);
        let decoded = decode_scene(
            scene,
            &mut videos,
            &mut images,
            &mut native_canvases,
            &text,
            &mut errors,
        );
        assert!(errors.is_empty());
        let layer = decoded.layers.first().expect("the script layer decoded");
        let DecodedContent::Frame(frame) = &layer.content else {
            panic!("script layer produced pixels");
        };
        assert_eq!((frame.width, frame.height), (100, 100));
        // The script changed only the centre from red to yellow before placement.
        let offset = (50 * 100 + 60) * 4;
        assert_eq!(&frame.rgba[offset..offset + 4], &[255, 255, 0, 255]);
        assert_eq!(&frame.rgba[offset + 4..offset + 8], &[255, 0, 0, 255]);
        // The label names the script, which is what a decode error will quote.
        let label = {
            let source = PreviewSource {
                animation: None,
                clip_id: 3,
                content: PreviewContent::Script {
                    plan: Box::new(ScriptRenderPlan {
                        options: Default::default(),
                        saving: false,
                        script_name: "uf_test".to_owned(),
                        body: String::new(),
                        tracks: Vec::new(),
                        checks: Vec::new(),
                        param: None,
                        dialog: None,
                        base: None,
                        camera: None,
                        pixels: None,
                        module_dir: None,
                        module_root: None,
                        module_code_page: None,
                        screen: (100, 100),
                        fps: 30.0,
                        layer: 1,
                        object_id: 3,
                        frame: 0,
                        totalframe: 30,
                    }),
                },
                timeline_layer: 1,
                transform: LayerTransform::default(),
                blend_mode: BlendMode::default(),
                crop: LayerCrop::default(),
                mask: None,
                effects: Vec::new(),
            };
            source.label()
        };
        assert_eq!(label, "ExEdit script uf_test");
    }

    #[test]
    fn a_failing_script_reports_the_clip_and_keeps_the_frame_empty() {
        let scene = PreviewScene {
            instance_key: 1,
            script_audio: None,
            width: 64,
            height: 64,
            camera: None,
            opaque_background: false,
            layers: vec![PreviewSource {
                clip_id: 4,
                animation: None,
                content: PreviewContent::Script {
                    plan: Box::new(ScriptRenderPlan {
                        options: Default::default(),
                        saving: false,
                        script_name: "uf_missing".to_owned(),
                        body: "return obj.getvalue(\"zoom\") + 100".to_owned(),
                        tracks: Vec::new(),
                        checks: Vec::new(),
                        param: None,
                        dialog: None,
                        base: None,
                        camera: None,
                        pixels: None,
                        module_dir: None,
                        module_root: None,
                        module_code_page: None,
                        screen: (64, 64),
                        fps: 30.0,
                        layer: 1,
                        object_id: 4,
                        frame: 0,
                        totalframe: 30,
                    }),
                },
                timeline_layer: 1,
                transform: LayerTransform::default(),
                blend_mode: BlendMode::default(),
                crop: LayerCrop::default(),
                mask: None,
                effects: Vec::new(),
            }],
        };
        let mut videos = HashMap::new();
        let mut images = ImageCache::default();
        let mut native_canvases = HashMap::new();
        let text = TextRasterizer::new();
        let mut errors = Vec::new();
        let decoded = decode_scene(
            scene,
            &mut videos,
            &mut images,
            &mut native_canvases,
            &text,
            &mut errors,
        );
        assert!(decoded.layers.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("clip #4"), "{:?}", errors[0]);
        assert!(errors[0].contains("uf_missing"), "{:?}", errors[0]);
    }

    #[test]
    fn stalled_consumer_retains_only_the_latest_completed_frame_and_export_can_repeat() {
        let (ready, received) = std::sync::mpsc::channel();
        let mut preview = MediaPreview::new(Arc::new(move || {
            let _ = ready.send(());
        }));
        let mut scene = empty_scene();
        scene.layers.push(shape_source(10));
        preview.request_fresh(scene.clone());
        received
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let old_frame = {
            let completed = preview.completed.lock().unwrap();
            let DecodedContent::Frame(frame) =
                &completed.as_ref().unwrap().batch.scene.layers[0].content
            else {
                panic!("expected frame")
            };
            Arc::downgrade(frame)
        };
        for _ in 0..8 {
            preview.request_fresh(scene.clone());
            received
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
        }
        assert!(old_frame.upgrade().is_none());
        assert_eq!(preview.poll().unwrap().generation, preview.generation);
        assert!(preview.poll().is_none());
        for _ in 0..8 {
            preview.request_fresh(scene.clone());
            received
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            assert_eq!(preview.poll().unwrap().generation, preview.generation);
        }
        preview.reset();
        assert!(preview.poll().is_none());
    }

    #[test]
    fn reset_and_budget_changes_reach_an_idle_worker_before_the_next_frame() {
        let queue = DecodeQueue::new();
        queue.submit(DecodeRequest {
            generation: 1,
            scene: empty_scene(),
            export_audio: None,
        });
        queue.clear();
        queue.submit(DecodeRequest {
            generation: 2,
            scene: empty_scene(),
            export_audio: None,
        });
        assert!(matches!(queue.take(), Some(DecodeWork::Reset)));
        assert!(matches!(
            queue.take(),
            Some(DecodeWork::Frame(DecodeRequest { generation: 2, .. }, _))
        ));
        queue.set_image_budget(1234);
        assert!(matches!(queue.take(), Some(DecodeWork::Reset)));
        queue.submit(DecodeRequest {
            generation: 3,
            scene: empty_scene(),
            export_audio: None,
        });
        assert!(matches!(queue.take(), Some(DecodeWork::Frame(_, 1234))));
        queue.stop();
        assert!(queue.take().is_none());
    }

    #[test]
    fn image_cache_evicts_lru_entries_and_never_keeps_oversized_frames() {
        let frame = |bytes: u32| {
            Arc::new(VideoFrame {
                revision: freya_nle_media::next_frame_revision(),
                width: bytes / 4,
                height: 1,
                rgba: vec![0; bytes as usize],
                timestamp_seconds: 0.0,
            })
        };
        let mut cache = ImageCache::default();
        cache.set_budget(8);
        cache.insert("a".into(), frame(4));
        cache.insert("b".into(), frame(4));
        assert!(cache.get(&"a".into()).is_some());
        cache.insert("c".into(), frame(4));
        assert!(cache.get(&"b".into()).is_none());
        assert!(cache.get(&"a".into()).is_some());
        let oversized = frame(12);
        cache.insert("large".into(), Arc::clone(&oversized));
        assert_eq!(oversized.rgba.len(), 12);
        assert!(!cache.frames.contains_key(&PathBuf::from("large")));
        assert_eq!(cache.bytes, 8);
        cache.set_budget(4);
        assert_eq!(cache.bytes, 4);
        cache.clear();
        assert_eq!(cache.bytes, 0);
        assert!(cache.frames.is_empty());
    }

    #[test]
    fn replacing_an_image_at_the_same_path_invalidates_cached_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("frame.img");
        std::fs::write(&path, b"aaaa").unwrap();
        let frame = || {
            Arc::new(VideoFrame {
                revision: freya_nle_media::next_frame_revision(),
                width: 1,
                height: 1,
                rgba: vec![1, 2, 3, 4],
                timestamp_seconds: 0.0,
            })
        };
        let mut cache = ImageCache::default();
        cache.set_budget(1024);
        cache.insert(path.clone(), frame());
        assert!(cache.get(&path).is_some());

        std::fs::write(&path, b"bbbbbbbb").unwrap();
        assert!(cache.get(&path).is_none());
        assert_eq!(cache.bytes, 0);

        cache.insert(path.clone(), frame());
        assert!(cache.get(&path).is_some());
    }

    #[test]
    fn active_video_paths_include_nested_scenes_and_masks() {
        use freya_nle_core::api::{SceneRenderPlan, TimelineState};
        let document = TimelineState::from_json(br#"{
            "version":3,"settings":{"width":64,"height":64,"fps":30,"sampleRate":48000},
            "scenes":[{"id":1,"name":"Root","duration":30}],
            "clips":[{"id":1,"sceneId":1,"type":"video","start":0,"duration":30,"layer":0,
            "effects":[{"id":"video","name":"Video","enabled":true,"params":{"path":"source.mkv"}}]}]
        }"#).unwrap().snapshot();
        let playback = SceneRenderPlan::from_document(&document, 1)
            .unwrap()
            .evaluate(0)
            .layers[0]
            .media
            .clone()
            .unwrap();
        let mut source = shape_source(10);
        source.content = PreviewContent::Media {
            path: "nested.mkv".into(),
            kind: DecodeKind::Video,
            playback: playback.clone(),
        };
        let mut nested = empty_scene();
        nested.layers.push(source.clone());
        let mut mask = empty_scene();
        source.content = PreviewContent::Media {
            path: "mask.mkv".into(),
            kind: DecodeKind::Video,
            playback,
        };
        mask.layers.push(source);
        let mut root_source = shape_source(20);
        root_source.content = PreviewContent::Scene {
            scene: Arc::new(nested),
        };
        root_source.mask = Some(Arc::new(mask));
        let mut root = empty_scene();
        root.layers.push(root_source);
        let mut paths = HashSet::new();
        collect_video_paths(&root, &mut paths);
        assert_eq!(
            paths,
            HashSet::from([PathBuf::from("nested.mkv"), PathBuf::from("mask.mkv")])
        );
    }

    fn shape_source(red: u8) -> PreviewSource {
        PreviewSource {
            animation: None,
            clip_id: 4,
            content: PreviewContent::Shape {
                plan: ShapeRenderPlan {
                    kind: ShapeKind::Polygon,
                    width: 200.0,
                    height: 100.0,
                    sides: 4,
                    sweep_degrees: 4.0,
                    corner_radius: 0.0,
                    inner_radius_percent: 50.0,
                    rotation_degrees: 0.0,
                    normalize_vertices: true,
                    even_sides_half_step: true,
                    edge_padding: 2.0,
                    fill_color: RgbaColor {
                        red,
                        green: 30,
                        blue: 40,
                        alpha: 255,
                    },
                    use_gradient: false,
                    gradient_color: RgbaColor {
                        red: 255,
                        green: 255,
                        blue: 255,
                        alpha: 255,
                    },
                    gradient_kind: ShapeGradientKind::Linear,
                    stroke_color: RgbaColor {
                        red: 255,
                        green: 255,
                        blue: 255,
                        alpha: 255,
                    },
                    stroke_width: 0.0,
                    dash_length: 0.0,
                    dash_space: 0.0,
                    opacity: 1.0,
                },
                timestamp_seconds: 0.0,
            },
            timeline_layer: 0,
            transform: LayerTransform::default(),
            blend_mode: BlendMode::Normal,
            crop: LayerCrop::default(),
            mask: None,
            effects: Vec::new(),
        }
    }

    #[test]
    fn shape_edits_invalidate_the_gpu_texture_at_the_same_frame() {
        assert_ne!(
            shape_source(10).render_cache_key(),
            shape_source(20).render_cache_key()
        );
    }

    #[test]
    fn export_requests_can_repeat_an_identical_static_scene() {
        let mut preview = MediaPreview::new(Arc::new(|| {}));
        let scene = PreviewScene {
            instance_key: 1,
            script_audio: None,
            width: 64,
            height: 64,
            camera: None,
            opaque_background: false,
            layers: Vec::new(),
        };

        preview.request(scene.clone());
        let first_generation = preview.generation;
        preview.request(scene.clone());
        assert_eq!(preview.generation, first_generation);
        preview.request_fresh(scene);
        assert_eq!(preview.generation, first_generation.wrapping_add(1));
    }

    #[test]
    fn decode_queue_keeps_only_the_newest_pending_request() {
        let queue = DecodeQueue::new();
        queue.submit(DecodeRequest {
            generation: 1,
            export_audio: None,
            scene: PreviewScene {
                instance_key: 1,
                script_audio: None,
                width: 1,
                height: 1,
                camera: None,
                opaque_background: false,
                layers: Vec::new(),
            },
        });
        queue.submit(DecodeRequest {
            generation: 2,
            export_audio: None,
            scene: PreviewScene {
                instance_key: 2,
                script_audio: None,
                width: 1,
                height: 1,
                camera: None,
                opaque_background: false,
                layers: Vec::new(),
            },
        });

        let DecodeWork::Frame(request, _) = queue.take().expect("latest request is available")
        else {
            panic!("expected frame");
        };
        assert_eq!(request.generation, 2);
        assert_eq!(request.scene.instance_key, 2);
    }

    #[test]
    fn playback_accepts_the_latest_completed_frame_without_waiting_for_the_latest_request() {
        let mut preview = MediaPreview::new(Arc::new(|| {}));
        let scene = PreviewScene {
            instance_key: 1,
            script_audio: None,
            width: 1,
            height: 1,
            camera: None,
            opaque_background: false,
            layers: Vec::new(),
        };

        preview.request_fresh(scene.clone());
        let first = preview.generation;
        preview.request_fresh(scene.clone());
        preview.request_fresh(scene);

        assert!(first < preview.generation);
        assert!(preview.accepts_completed_generation(first));
        assert!(!preview.accepts_completed_generation(first));
        assert!(preview.accepts_completed_generation(preview.generation));
    }

    #[test]
    fn invalidating_pending_rejects_in_flight_results_before_the_next_request() {
        let mut preview = MediaPreview::new(Arc::new(|| {}));
        let scene = PreviewScene {
            instance_key: 1,
            script_audio: None,
            width: 1,
            height: 1,
            camera: None,
            opaque_background: false,
            layers: Vec::new(),
        };

        preview.request_fresh(scene.clone());
        let stale = preview.generation;
        preview.invalidate_pending();
        preview.request_fresh(scene);
        assert!(!preview.accepts_completed_generation(stale));
        assert!(preview.accepts_completed_generation(preview.generation));
    }

    #[test]
    fn a_completed_frame_can_be_drained_before_an_edit_invalidates_pending_work() {
        let (ready, received) = std::sync::mpsc::channel();
        let mut preview = MediaPreview::new(Arc::new(move || {
            let _ = ready.send(());
        }));
        let scene = empty_scene();
        preview.request_fresh(scene.clone());
        received
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let completed = preview.generation;
        assert_eq!(
            preview.poll().expect("completed frame").generation,
            completed
        );

        preview.invalidate_pending();
        preview.request_fresh(scene);
        assert!(!preview.accepts_completed_generation(completed));
        assert!(preview.accepts_completed_generation(preview.generation));
    }

    #[test]
    fn reset_rejects_results_from_the_previous_preview_source() {
        let mut preview = MediaPreview::new(Arc::new(|| {}));
        let scene = PreviewScene {
            instance_key: 1,
            script_audio: None,
            width: 1,
            height: 1,
            camera: None,
            opaque_background: false,
            layers: Vec::new(),
        };

        preview.request_fresh(scene);
        let stale = preview.generation;
        preview.reset();

        assert!(!preview.accepts_completed_generation(stale));
    }

    fn text_source(content: &str) -> PreviewSource {
        PreviewSource {
            animation: None,
            clip_id: 5,
            content: PreviewContent::Text {
                plan: TextRenderPlan {
                    content: content.to_owned(),
                    runs: Vec::new(),
                    runs_authoritative: false,
                    font_family: "sans-serif".to_owned(),
                    font_size: 48.0,
                    bold: false,
                    italic: false,
                    letter_spacing: 0.0,
                    line_spacing: 0.0,
                    alignment: TextAlignment::Center,
                    color: RgbaColor {
                        red: 255,
                        green: 255,
                        blue: 255,
                        alpha: 255,
                    },
                    outline_enabled: false,
                    outline_color: RgbaColor {
                        red: 0,
                        green: 0,
                        blue: 0,
                        alpha: 255,
                    },
                    outline_width: 2.0,
                    shadow_enabled: false,
                    shadow_color: RgbaColor {
                        red: 0,
                        green: 0,
                        blue: 0,
                        alpha: 128,
                    },
                    shadow_offset_x: 5.0,
                    shadow_offset_y: 5.0,
                    background_enabled: false,
                    background_color: RgbaColor {
                        red: 0,
                        green: 0,
                        blue: 0,
                        alpha: 128,
                    },
                    background_radius: 10.0,
                    background_padding_x: 20.0,
                    background_padding_y: 10.0,
                    opacity: 1.0,
                },
            },
            timeline_layer: 0,
            transform: LayerTransform::default(),
            blend_mode: BlendMode::Normal,
            crop: LayerCrop::default(),
            mask: None,
            effects: Vec::new(),
        }
    }

    #[test]
    fn text_edits_invalidate_the_gpu_texture_at_the_same_frame() {
        assert_ne!(
            text_source("before").render_cache_key(),
            text_source("after").render_cache_key()
        );
    }

    #[test]
    fn nested_preview_decodes_leaf_layers_into_the_scene_tree() {
        let root = PreviewScene {
            instance_key: 11,
            script_audio: None,
            width: 1280,
            height: 720,
            camera: None,
            opaque_background: false,
            layers: vec![PreviewSource {
                clip_id: 9,
                animation: None,
                content: PreviewContent::Scene {
                    scene: Arc::new(PreviewScene {
                        instance_key: 22,
                        script_audio: None,
                        width: 640,
                        height: 360,
                        camera: None,
                        opaque_background: false,
                        layers: vec![shape_source(10)],
                    }),
                },
                timeline_layer: 3,
                transform: LayerTransform::default(),
                blend_mode: BlendMode::Normal,
                crop: LayerCrop::default(),
                mask: None,
                effects: Vec::new(),
            }],
        };
        let mut errors = Vec::new();
        let decoded = decode_scene(
            root,
            &mut HashMap::new(),
            &mut ImageCache::default(),
            &mut HashMap::new(),
            &TextRasterizer::new(),
            &mut errors,
        );
        assert!(errors.is_empty());
        assert_eq!(decoded.instance_key, 11);
        assert_eq!(decoded.layers.len(), 1);
        let DecodedContent::Scene(nested) = &decoded.layers[0].content else {
            panic!("root layer should remain a nested scene");
        };
        assert_eq!(nested.instance_key, 22);
        assert_eq!(nested.layers.len(), 1);
        assert!(matches!(nested.layers[0].content, DecodedContent::Frame(_)));
    }

    #[test]
    fn native_canvas_frames_are_cached_by_dimensions() {
        let content = PreviewContent::NativeCanvas {
            width: 64,
            height: 32,
        };
        let mut videos = HashMap::new();
        let mut images = ImageCache::default();
        let mut native_canvases = HashMap::new();
        let text = TextRasterizer::new();
        let first = decode_source(
            &content,
            &mut videos,
            &mut images,
            &mut native_canvases,
            &text,
        )
        .expect("native canvas decodes");
        let second = decode_source(
            &content,
            &mut videos,
            &mut images,
            &mut native_canvases,
            &text,
        )
        .expect("native canvas reuses its frame");
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.rgba.len(), 64 * 32 * 4);

        let different = decode_source(
            &PreviewContent::NativeCanvas {
                width: 32,
                height: 64,
            },
            &mut videos,
            &mut images,
            &mut native_canvases,
            &text,
        )
        .expect("different native canvas decodes");
        assert!(!Arc::ptr_eq(&first, &different));

        for width in 1..=32 {
            decode_source(
                &PreviewContent::NativeCanvas { width, height: 1 },
                &mut videos,
                &mut images,
                &mut native_canvases,
                &text,
            )
            .expect("native canvas dimension change decodes");
        }
        let cached_bytes = native_canvases
            .values()
            .map(|cached| cached.rgba.len())
            .sum::<usize>();
        assert!(cached_bytes <= MAX_NATIVE_CANVAS_CACHE_BYTES);
    }

    #[test]
    fn frame_buffer_captures_only_strictly_smaller_qt_layers() {
        let mut front = shape_source(10);
        front.timeline_layer = 1;
        let mut same = shape_source(20);
        same.timeline_layer = 3;
        let mut behind = shape_source(30);
        behind.timeline_layer = 5;
        let scene = frame_buffer_scene(
            44,
            1920,
            1080,
            None,
            3,
            true,
            &[front.clone(), same, behind],
        );
        assert_eq!(scene.instance_key, 44);
        assert!(scene.opaque_background);
        assert_eq!(scene.layers, vec![front]);
    }

    #[test]
    fn upper_object_mask_uses_the_first_source_on_the_nearest_smaller_layer() {
        let mut layer_one = shape_source(10);
        layer_one.timeline_layer = 1;
        let mut first_layer_two = shape_source(20);
        first_layer_two.timeline_layer = 2;
        let mut second_layer_two = shape_source(30);
        second_layer_two.timeline_layer = 2;
        let scene = upper_object_mask_scene(
            55,
            1920,
            1080,
            None,
            4,
            &[layer_one, first_layer_two.clone(), second_layer_two],
        )
        .expect("nearest upper mask");
        assert_eq!(scene.layers, vec![first_layer_two]);
        assert!(!scene.opaque_background);
    }

    fn count_preview_scene_nodes(scene: &PreviewScene, seen: &mut HashSet<usize>) -> usize {
        if !seen.insert(scene as *const PreviewScene as usize) {
            return 0;
        }
        let mut count = 1;
        for layer in &scene.layers {
            if let PreviewContent::Scene { scene } = &layer.content {
                count += count_preview_scene_nodes(scene, seen);
            }
            if let Some(mask) = &layer.mask {
                count += count_preview_scene_nodes(mask, seen);
            }
        }
        count
    }

    fn count_decoded_scene_nodes(scene: &DecodedScene, seen: &mut HashSet<usize>) -> usize {
        if !seen.insert(scene as *const DecodedScene as usize) {
            return 0;
        }
        let mut count = 1;
        for layer in &scene.layers {
            if let DecodedContent::Scene(scene) = &layer.content {
                count += count_decoded_scene_nodes(scene, seen);
            }
            if let Some(mask) = &layer.mask {
                count += count_decoded_scene_nodes(mask, seen);
            }
        }
        count
    }

    #[test]
    fn repeated_frame_buffer_and_clipped_captures_share_one_tree_and_one_decode() {
        const PAIRS: i32 = 22;
        let mut clips = vec![json!({
            "id": 1, "sceneId": 1, "type": "rect", "start": 0, "duration": 30,
            "layer": 0, "effects": [{"id": "rect", "params": {"sizeW": 20, "sizeH": 20}}]
        })];
        let mut id = 2;
        for pair in 0..PAIRS {
            clips.push(json!({
                "id": id, "sceneId": 1, "type": "rect", "start": 0, "duration": 30,
                "layer": pair * 2 + 1, "clipByUpperObject": true,
                "effects": [{"id": "rect", "params": {"sizeW": 20, "sizeH": 20}}]
            }));
            id += 1;
            clips.push(json!({
                "id": id, "sceneId": 1, "type": "frame_buffer", "start": 0, "duration": 30,
                "layer": pair * 2 + 2,
                "effects": [
                    {"id": "frame_buffer", "params": {"replaceBelow": true}},
                    {"id": "monochrome", "params": {"strength": 100.0}}
                ]
            }));
            id += 1;
        }
        let value = json!({
            "version": 3,
            "scenes": [{"id": 1, "name": "Root", "duration": 30}],
            "clips": clips
        });
        let document = TimelineState::from_json(&serde_json::to_vec(&value).unwrap())
            .expect("shared-capture fixture")
            .snapshot();
        let mut planner = PreviewPlanner::new(&document, None);
        let planned = planner.build(&document, 1, 0).expect("scene plans");

        let mut seen = HashSet::new();
        let preview_nodes = count_preview_scene_nodes(&planned.scene, &mut seen);
        assert!(
            preview_nodes <= 4 * PAIRS as usize + 2,
            "the retained preview tree must stay linear, got {preview_nodes} nodes"
        );
        // Build the same capture graph independently: pointer equality must not be
        // the only route to a quick answer for content-equivalent scenes.
        let mut second_planner = PreviewPlanner::new(&document, None);
        let second = second_planner
            .build(&document, 1, 0)
            .expect("second scene plan");
        assert_eq!(planned.scene, second.scene);

        let mut videos = HashMap::new();
        let mut images = ImageCache::default();
        let mut native_canvases = HashMap::new();
        let text = TextRasterizer::new();
        let mut errors = Vec::new();
        let decoded = decode_scene(
            planned.scene,
            &mut videos,
            &mut images,
            &mut native_canvases,
            &text,
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:?}");
        let mut seen = HashSet::new();
        let decoded_nodes = count_decoded_scene_nodes(&decoded, &mut seen);
        assert!(
            decoded_nodes <= preview_nodes + 1,
            "shared captures must decode once: {decoded_nodes} decoded nodes for {preview_nodes} preview nodes"
        );
    }
}
