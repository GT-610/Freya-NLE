use crate::decode::{
    DecodeKind, PreviewContent, PreviewScene, PreviewSource, ScriptAudioPlan, frame_buffer_scene,
    upper_object_mask_scene,
};
use freya_nle_core::api::{
    AudioLayerPlan, EvaluatedEffect, MediaKind, NestedAudioTiming, ProjectDocument,
    RenderLayerPlan, SceneRenderPlan,
};
use freya_nle_render::{
    BlendMode, LayerCrop, LayerTransform, NativeRenderDefinition, TextRasterizer, VisualEffect,
    script_text_measure,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct PlannedPreview {
    pub scene: PreviewScene,
    pub audio: Vec<AudioLayerPlan>,
    pub warnings: Vec<String>,
    /// Visual work the planner refused and the decoder will never receive, so
    /// an export cannot publish those frames as a complete result.
    pub omitted_animation: Vec<String>,
}

/// One audio planning walk: the document it reads plus the interval and the
/// accumulators it carries down through nested scenes.
struct AudioWalk<'a> {
    document: &'a ProjectDocument,
    /// The root scene's frame rate, which nested scenes convert through.
    root_fps: f64,
    /// Where the current output interval starts.
    start: f64,
    /// The interval end, shortened as each scene advances a frame.
    end: &'a mut f64,
    /// Scenes above this one, so a cycle cannot recurse forever.
    stack: &'a mut Vec<i32>,
    /// The plans collected so far.
    audio: &'a mut Vec<AudioLayerPlan>,
}

#[derive(Clone, Copy)]
struct SceneAudioClock {
    frame: f64,
    rate: f64,
}

pub struct PreviewPlanner {
    saving: bool,
    plans: BTreeMap<i32, SceneRenderPlan>,
    project_directory: Option<PathBuf>,
    native_definitions: BTreeMap<String, NativeRenderDefinition>,
    /// Object ids the catalog knows about. Empty when the planner has no
    /// catalog, in which case object diagnostics stay silent.
    known_objects: BTreeSet<String>,
    /// Effect ids already reported as having no renderer, so a malformed
    /// package does not print a warning on every frame.
    warned_effects: BTreeSet<String>,
    warned_objects: BTreeSet<String>,
    /// Scene-graph problems already reported, keyed by the message, so an
    /// export that plans every frame does not repeat one broken reference
    /// hundreds of times and push the earlier records out of the log window.
    warned_scene_problems: BTreeSet<String>,
    /// Shared with each scene plan so animation scripts can measure text.
    text: TextRasterizer,
}

impl PreviewPlanner {
    pub fn new(document: &ProjectDocument, project_path: Option<&Path>) -> Self {
        Self::with_media_directory(
            document,
            project_path.and_then(Path::parent).map(Path::to_path_buf),
        )
    }

    /// Builds a planner whose relative media resolves against `directory`.
    ///
    /// Separate from [`Self::new`] because a session restored from a backup is
    /// unsaved and has no project file, but its media still sits beside the
    /// project the backup was taken from.
    pub fn with_media_directory(_document: &ProjectDocument, directory: Option<PathBuf>) -> Self {
        Self {
            saving: false,
            plans: BTreeMap::new(),
            project_directory: directory,
            native_definitions: BTreeMap::new(),
            known_objects: BTreeSet::new(),
            warned_effects: BTreeSet::new(),
            warned_objects: BTreeSet::new(),
            warned_scene_problems: BTreeSet::new(),
            text: TextRasterizer::new(),
        }
    }

    /// Export planners use the output path even for nested scenes and retries.
    pub fn set_exporting(&mut self, saving: bool) {
        self.saving = saving;
        for plan in self.plans.values_mut() {
            plan.set_exporting(saving);
        }
    }

    pub fn set_known_objects(&mut self, ids: impl IntoIterator<Item = String>) {
        self.known_objects = ids.into_iter().collect();
    }

    pub fn set_native_definitions(
        &mut self,
        definitions: impl IntoIterator<Item = NativeRenderDefinition>,
    ) {
        self.native_definitions = definitions
            .into_iter()
            .map(|definition| (definition.id.clone(), definition))
            .collect();
    }

    pub fn rebuild(&mut self, document: &ProjectDocument, project_path: Option<&Path>) {
        self.rebuild_with_media_directory(
            document,
            project_path.and_then(Path::parent).map(Path::to_path_buf),
        );
    }

    /// Rebuilds against an explicit media directory; see
    /// [`Self::with_media_directory`].
    pub fn rebuild_with_media_directory(
        &mut self,
        _document: &ProjectDocument,
        directory: Option<PathBuf>,
    ) {
        self.plans.clear();
        self.project_directory = directory;
        // Scene problems are keyed by clip and scene ids, which only mean
        // something inside one document: another project that reuses an id
        // must still report its own broken reference. The catalog-keyed sets
        // above stay, since a package id means the same thing everywhere.
        self.warned_scene_problems.clear();
    }

    // Bake only scenes reached by preview, nesting, or audio, rather than
    // rebuilding every unopened scene after each document revision.
    fn scene_plan(
        &mut self,
        document: &ProjectDocument,
        scene_id: i32,
    ) -> Option<&mut SceneRenderPlan> {
        match self.plans.entry(scene_id) {
            std::collections::btree_map::Entry::Occupied(entry) => Some(entry.into_mut()),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let mut plan = SceneRenderPlan::from_document(document, scene_id).ok()?;
                plan.set_exporting(self.saving);
                plan.set_text_measure(script_text_measure(self.text.clone()));
                Some(entry.insert(plan))
            }
        }
    }

    pub fn build(
        &mut self,
        document: &ProjectDocument,
        scene_id: i32,
        frame: i32,
    ) -> Option<PlannedPreview> {
        let mut stack = vec![scene_id];
        let mut warnings = Vec::new();
        let mut omitted_animation = Vec::new();
        let root_key = scene_instance_key(0, scene_id, scene_id);
        let mut root_audio = Vec::new();
        let mut scene = self.build_scene(
            document,
            scene_id,
            frame,
            root_key,
            &mut stack,
            &mut warnings,
            &mut omitted_animation,
            Some(&mut root_audio),
        )?;
        // The root evaluation already produced its audio layers. Only a nested
        // scene can advance on a different clock inside this output frame, so
        // the second interval walk is needed only when the tree actually nests.
        let has_nested = scene
            .layers
            .iter()
            .any(|layer| matches!(layer.content, PreviewContent::Scene { .. }));
        let audio = if has_nested {
            self.build_audio_segments(document, scene_id, frame, root_key, &mut warnings)
        } else {
            root_audio
                .into_iter()
                .map(|mut plan| {
                    plan.nested_timing = Some(NestedAudioTiming {
                        instance_key: root_key,
                        frame: f64::from(frame),
                        fps: document
                            .scenes
                            .iter()
                            .find(|scene| scene.id == scene_id)
                            .map_or(1.0, |scene| scene.fps),
                        rate: 1.0,
                        start_fraction: 0.0,
                        end_fraction: 1.0,
                    });
                    plan
                })
                .collect()
        };
        // One root mix for the whole tree. A module can call getaudio without
        // that name appearing anywhere in the object's own script body.
        if scene.has_scripts() {
            let fps = document.scenes.iter().find(|s| s.id == scene_id)?.fps;
            let sources = audio
                .iter()
                .filter_map(|plan| {
                    let path = resolve_project_path(
                        self.project_directory.as_deref(),
                        plan.source_path.as_deref()?,
                    );
                    Some(freya_nle_audio::TimelineAudioSource {
                        path,
                        plan: plan.clone(),
                    })
                })
                .collect();
            scene.script_audio = Some(
                ScriptAudioPlan {
                    frame,
                    fps,
                    sample_rate: document.settings.sample_rate.max(1) as u32,
                    sources,
                }
                .into(),
            );
        }
        Some(PlannedPreview {
            scene,
            audio,
            warnings,
            omitted_animation,
        })
    }

    /// Split the output frame wherever an active scene advances to another
    /// frame. Each interval has a stable set of clips and solo states.
    fn build_audio_segments(
        &mut self,
        document: &ProjectDocument,
        scene_id: i32,
        frame: i32,
        instance_key: u64,
        warnings: &mut Vec<String>,
    ) -> Vec<AudioLayerPlan> {
        let Some(root_fps) = document
            .scenes
            .iter()
            .find(|s| s.id == scene_id)
            .map(|s| s.fps)
            .filter(|fps| fps.is_finite() && *fps > 0.0)
        else {
            return Vec::new();
        };
        let mut result = Vec::new();
        let mut start = 0.0;
        for _ in 0..8192 {
            if start >= 1.0 {
                return result;
            }
            let mut end = 1.0;
            let mut interval = Vec::new();
            self.collect_audio_interval(
                scene_id,
                instance_key,
                SceneAudioClock {
                    frame: f64::from(frame) + start,
                    rate: 1.0,
                },
                &mut AudioWalk {
                    document,
                    root_fps,
                    start,
                    end: &mut end,
                    stack: &mut vec![scene_id],
                    audio: &mut interval,
                },
            );
            // Rounding at a scene boundary must not trap planning in one interval.
            if end <= start + 1e-12 {
                end = (start + 1e-12).min(1.0);
            }
            for mut plan in interval {
                if let Some(timing) = &mut plan.nested_timing {
                    timing.start_fraction = start;
                    timing.end_fraction = end;
                }
                result.push(plan);
            }
            start = end;
        }
        if start < 1.0 {
            self.warn_once(
                warnings,
                "audio frame exceeds the 8192-interval nesting limit; remaining audio is silent"
                    .to_string(),
            );
        }
        result
    }

    fn collect_audio_interval(
        &mut self,
        scene_id: i32,
        instance_key: u64,
        clock: SceneAudioClock,
        walk: &mut AudioWalk<'_>,
    ) {
        let document = walk.document;
        let (root_fps, start) = (walk.root_fps, walk.start);
        let Some(scene) = document.scenes.iter().find(|scene| scene.id == scene_id) else {
            return;
        };
        let fps = scene.fps;
        if !fps.is_finite()
            || fps <= 0.0
            || !clock.frame.is_finite()
            || !clock.rate.is_finite()
            || clock.rate <= 0.0
        {
            return;
        }
        let frames_per_output_frame = clock.rate * fps / root_fps;
        if !frames_per_output_frame.is_finite() || frames_per_output_frame <= 0.0 {
            return;
        }
        if clock.frame < 0.0 {
            *walk.end = (*walk.end).min(start + -clock.frame / frames_per_output_frame);
            return;
        }
        if clock.frame >= f64::from(scene.duration) {
            return;
        }
        let current = clock.frame.floor();
        *walk.end =
            (*walk.end).min(start + (current + 1.0 - clock.frame) / frames_per_output_frame);
        let Some(plan) = self.scene_plan(document, scene_id) else {
            return;
        };
        let evaluated = plan.evaluate_visible(current as i32, &scene.hidden_layers);
        for mut layer in evaluated.audio {
            layer.nested_timing = Some(NestedAudioTiming {
                instance_key,
                frame: clock.frame,
                fps,
                rate: clock.rate,
                start_fraction: start,
                end_fraction: 1.0,
            });
            walk.audio.push(layer);
        }
        for layer in evaluated.layers {
            let Some(nested) = layer.nested_scene else {
                continue;
            };
            if walk.stack.len() >= 32 || walk.stack.contains(&nested.target_scene_id) {
                continue;
            }
            let Some(child) = document
                .scenes
                .iter()
                .find(|scene| scene.id == nested.target_scene_id)
            else {
                continue;
            };
            let child_frame =
                nested.target_position + (clock.frame - current) * nested.speed * child.fps / fps;
            let child_clock = SceneAudioClock {
                frame: child_frame,
                rate: clock.rate * nested.speed,
            };
            walk.stack.push(nested.target_scene_id);
            self.collect_audio_interval(
                nested.target_scene_id,
                scene_instance_key(instance_key, layer.clip_id, nested.target_scene_id),
                child_clock,
                walk,
            );
            walk.stack.pop();
        }
    }

    /// Adds a diagnostic the first time this planner meets the problem.
    fn warn_once(&mut self, warnings: &mut Vec<String>, message: String) {
        if self.warned_scene_problems.insert(message.clone()) {
            warnings.push(message);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_scene(
        &mut self,
        document: &ProjectDocument,
        scene_id: i32,
        frame: i32,
        instance_key: u64,
        stack: &mut Vec<i32>,
        warnings: &mut Vec<String>,
        omitted_animation: &mut Vec<String>,
        root_audio: Option<&mut Vec<AudioLayerPlan>>,
    ) -> Option<PreviewScene> {
        let (width, height, fps, hidden_layers) = document
            .scenes
            .iter()
            .find(|scene| scene.id == scene_id)
            .map(|scene| {
                (
                    scene.width.max(1) as u32,
                    scene.height.max(1) as u32,
                    scene.fps,
                    &scene.hidden_layers,
                )
            })?;
        let mut frame_plan = self
            .scene_plan(document, scene_id)?
            .evaluate_visible(frame, hidden_layers);
        if let Some(audio) = root_audio {
            *audio = std::mem::take(&mut frame_plan.audio);
        }
        omitted_animation.append(&mut frame_plan.omitted_animation);
        let camera = frame_plan.camera;
        let mut planned_layers = frame_plan.layers;
        planned_layers.sort_by_key(|layer| layer.timeline_layer);
        let mut sources = Vec::with_capacity(planned_layers.len());
        for layer in planned_layers {
            let clear_below = layer.clip_type == "frame_buffer"
                && effect_bool(&layer, "frame_buffer", "clearBelow");
            let replace_below = layer.clip_type == "frame_buffer"
                && effect_bool(&layer, "frame_buffer", "replaceBelow");
            let blend_mode = if clear_below {
                BlendMode::Normal
            } else {
                layer_blend_mode(&layer)
            };
            let crop = layer_crop(&layer);
            let backface_visible = effect_bool_or(&layer, "transform", "backfaceVisible", true);
            let mut unrouted = Vec::new();
            let effects = layer_visual_effects(
                &layer.effects,
                layer.relative_frame,
                layer.duration_frames,
                fps,
                &self.native_definitions,
                &mut unrouted,
            );
            for id in unrouted {
                // A clip's own object entry carries the clip type as its effect
                // id and is drawn by the object plan, not by this pass.
                if id == layer.clip_type {
                    continue;
                }
                if self.warned_effects.insert(id.clone()) {
                    warnings.push(format!(
                        "effect {id} has no preview renderer and will not draw"
                    ));
                }
            }
            let (content, content_opacity) = if layer.clip_type == "frame_buffer" {
                let capture_key =
                    auxiliary_scene_instance_key(instance_key, layer.clip_id, "frame-buffer");
                (
                    PreviewContent::Scene {
                        scene: Arc::new(frame_buffer_scene(
                            capture_key,
                            width,
                            height,
                            camera,
                            layer.timeline_layer,
                            clear_below,
                            &sources,
                        )),
                    },
                    1.0,
                )
            } else if let Some(media) = layer.media {
                let path = resolve_project_path(self.project_directory.as_deref(), &media.path);
                let kind = match media.kind {
                    MediaKind::Image => DecodeKind::Image,
                    MediaKind::Video => DecodeKind::Video,
                };
                let opacity = media.opacity;
                (
                    PreviewContent::Media {
                        path,
                        kind,
                        playback: media,
                    },
                    opacity,
                )
            } else if let Some(shape) = layer.shape {
                let opacity = shape.opacity;
                (
                    PreviewContent::Shape {
                        plan: shape,
                        timestamp_seconds: f64::from(layer.relative_frame) / fps.max(1.0),
                    },
                    opacity,
                )
            } else if let Some(text) = layer.text {
                let opacity = text.opacity;
                (PreviewContent::Text { plan: text }, opacity)
            } else if let Some(procedural) = layer.procedural {
                let opacity = procedural.opacity();
                (
                    PreviewContent::Procedural {
                        plan: procedural,
                        timestamp_seconds: f64::from(layer.relative_frame) / fps.max(1.0),
                    },
                    opacity,
                )
            } else if let Some(script) = layer.script {
                (
                    PreviewContent::Script {
                        plan: Box::new(script),
                    },
                    1.0,
                )
            } else if let Some(nested) = layer.nested_scene {
                if stack.contains(&nested.target_scene_id) {
                    self.warn_once(
                        warnings,
                        format!(
                            "clip #{} recursively references scene #{}",
                            layer.clip_id, nested.target_scene_id
                        ),
                    );
                    continue;
                }
                if stack.len() >= 32 {
                    self.warn_once(
                        warnings,
                        format!("clip #{} exceeds the 32-scene nesting limit", layer.clip_id),
                    );
                    continue;
                }
                stack.push(nested.target_scene_id);
                let nested_key =
                    scene_instance_key(instance_key, layer.clip_id, nested.target_scene_id);
                let nested_scene = self.build_scene(
                    document,
                    nested.target_scene_id,
                    nested.target_frame,
                    nested_key,
                    stack,
                    warnings,
                    omitted_animation,
                    None,
                );
                stack.pop();
                let Some(nested_scene) = nested_scene else {
                    self.warn_once(
                        warnings,
                        format!(
                            "clip #{} targets missing scene #{}",
                            layer.clip_id, nested.target_scene_id
                        ),
                    );
                    continue;
                };
                (
                    PreviewContent::Scene {
                        scene: Arc::new(nested_scene),
                    },
                    nested.opacity,
                )
            } else if self
                .native_definitions
                .get(&layer.clip_type)
                .is_some_and(|definition| definition.kind == "object")
            {
                let opacity = layer
                    .effects
                    .iter()
                    .find(|effect| effect.id == layer.clip_type)
                    .map(|effect| evaluated_effect_number(effect, "opacity", 1.0))
                    .unwrap_or(1.0)
                    .clamp(0.0, 1.0);
                (PreviewContent::NativeCanvas { width, height }, opacity)
            } else {
                if !self.known_objects.is_empty()
                    && !self.known_objects.contains(&layer.clip_type)
                    && !matches!(
                        layer.clip_type.as_str(),
                        "audio" | "camera" | "camera_control" | "GroupControl" | "frame_buffer"
                    )
                    && self.warned_objects.insert(layer.clip_type.clone())
                {
                    warnings.push(format!(
                        "object {} is not in the catalog and will not draw",
                        layer.clip_type
                    ));
                }
                if layer.clip_type == "scene" {
                    self.warn_once(
                        warnings,
                        format!("clip #{} has no valid target scene", layer.clip_id),
                    );
                }
                continue;
            };
            let mask = if layer.clip_by_upper_object && layer.timeline_layer > 0 {
                let mask_key =
                    auxiliary_scene_instance_key(instance_key, layer.clip_id, "upper-mask");
                upper_object_mask_scene(
                    mask_key,
                    width,
                    height,
                    camera,
                    layer.timeline_layer,
                    &sources,
                )
                .map(Arc::new)
            } else {
                None
            };
            if replace_below {
                // An imported filter-effect object filters the composition below it.
                // Its frame buffer already captured those sources; do not also keep
                // the original lower layers in this outer scene.
                sources.retain(|source| source.timeline_layer >= layer.timeline_layer);
            }
            let animation = layer.animation.and_then(|plan| {
                let last = plan.scripts.last()?.effect_index();
                let mut passes = 0;
                for effect in layer.effects.iter().take_while(|e| e.effect_index <= last) {
                    let count = layer_visual_effects(
                        std::slice::from_ref(effect),
                        layer.relative_frame,
                        layer.duration_frames,
                        fps,
                        &self.native_definitions,
                        &mut Vec::new(),
                    )
                    .len();
                    if count != 0
                        && !plan
                            .scripts
                            .iter()
                            .any(|s| s.effect_index() == effect.effect_index)
                    {
                        let message = format!(
                            "clip #{} animation needs pixels after GPU effect {}",
                            layer.clip_id, effect.id
                        );
                        omitted_animation.push(message.clone());
                        self.warn_once(warnings, message);
                        return None;
                    }
                    passes += count;
                }
                if matches!(
                    content,
                    PreviewContent::Scene { .. } | PreviewContent::NativeCanvas { .. }
                ) {
                    let message = format!(
                        "clip #{} animation needs a GPU-rendered object",
                        layer.clip_id
                    );
                    omitted_animation.push(message.clone());
                    self.warn_once(warnings, message);
                    return None;
                }
                Some((plan, passes))
            });
            sources.push(PreviewSource {
                clip_id: layer.clip_id,
                animation,
                content,
                timeline_layer: layer.timeline_layer,
                transform: LayerTransform {
                    x: layer.transform.x,
                    y: layer.transform.y,
                    z: layer.transform.z,
                    scale_percent: layer.transform.scale_percent,
                    aspect: layer.transform.aspect,
                    rotation_x_degrees: layer.transform.rotation_x,
                    rotation_y_degrees: layer.transform.rotation_y,
                    rotation_z_degrees: layer.transform.rotation_z,
                    pivot_x: layer.transform.pivot_x,
                    pivot_y: layer.transform.pivot_y,
                    pivot_z: layer.transform.pivot_z,
                    opacity: content_opacity * layer.transform.opacity,
                    backface_visible,
                },
                blend_mode,
                crop,
                mask,
                effects,
            });
        }
        Some(PreviewScene {
            instance_key,
            script_audio: None,
            width,
            height,
            camera,
            opaque_background: false,
            layers: sources,
        })
    }
}

fn resolve_project_path(project_directory: Option<&Path>, source: &str) -> PathBuf {
    let path = PathBuf::from(source);
    if path.is_relative()
        && let Some(directory) = project_directory
    {
        return directory.join(path);
    }
    path
}

fn scene_instance_key(parent: u64, clip_id: i32, scene_id: i32) -> u64 {
    let mut hasher = DefaultHasher::new();
    parent.hash(&mut hasher);
    clip_id.hash(&mut hasher);
    scene_id.hash(&mut hasher);
    hasher.finish()
}

fn auxiliary_scene_instance_key(parent: u64, clip_id: i32, kind: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    parent.hash(&mut hasher);
    clip_id.hash(&mut hasher);
    kind.hash(&mut hasher);
    hasher.finish()
}

#[derive(Clone, Copy)]
struct ParsedColor([u8; 4]);

impl ParsedColor {
    fn to_srgba_unmultiplied(self) -> [u8; 4] {
        self.0
    }
}

fn parse_qt_color(value: &str) -> Option<ParsedColor> {
    let digits = value.strip_prefix('#')?;
    let parsed = u32::from_str_radix(digits, 16).ok()?;
    Some(ParsedColor(match digits.len() {
        6 => [
            ((parsed >> 16) & 0xff) as u8,
            ((parsed >> 8) & 0xff) as u8,
            (parsed & 0xff) as u8,
            255,
        ],
        8 => [
            ((parsed >> 16) & 0xff) as u8,
            ((parsed >> 8) & 0xff) as u8,
            (parsed & 0xff) as u8,
            ((parsed >> 24) & 0xff) as u8,
        ],
        _ => return None,
    }))
}
fn effect_value<'a>(
    layer: &'a RenderLayerPlan,
    effect_id: &str,
    name: &str,
) -> Option<&'a serde_json::Value> {
    layer
        .effects
        .iter()
        .find(|effect| effect.id == effect_id)
        .and_then(|effect| effect.params.get(name))
        .map(value_payload)
}

fn evaluated_effect_value<'a>(effect: &'a EvaluatedEffect, name: &str) -> Option<&'a Value> {
    effect.params.get(name).map(value_payload)
}

/// Converts ExEdit's 色ずれ fields into the channel sampling offsets used by the
/// chromatic aberration shader. ExEdit's angle is measured clockwise from "up",
/// and it is the *movement* of the two named channels: red+green, red+blue or
/// green+blue. Sampling offsets have the opposite sign. `strength` scales the
/// separation from 0 to 100 percent.
fn exo_color_shift_offsets(
    width: f32,
    angle_degrees: f32,
    strength: f32,
    shift_type: f32,
) -> [[f32; 2]; 3] {
    let distance = width.clamp(0.0, 2000.0) * (strength.clamp(0.0, 100.0) / 100.0);
    let radians = angle_degrees.to_radians();
    let moving = [radians.sin() * distance, -radians.cos() * distance];
    let mut offsets = [[0.0f32; 2]; 3];
    let (first, second) = match shift_type.round().clamp(0.0, 5.0) as i32 % 3 {
        0 => (0, 1), // 赤緑
        1 => (0, 2), // 赤青
        _ => (1, 2), // 緑青
    };
    offsets[first] = [-moving[0], -moving[1]];
    offsets[second] = moving;
    offsets
}

fn evaluated_effect_number(effect: &EvaluatedEffect, name: &str, fallback: f32) -> f32 {
    evaluated_effect_value(effect, name)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .map_or(fallback, |value| value as f32)
}

fn evaluated_effect_bool(effect: &EvaluatedEffect, name: &str, fallback: bool) -> bool {
    let Some(value) = evaluated_effect_value(effect, name) else {
        return fallback;
    };
    value.as_bool().unwrap_or_else(|| {
        value
            .as_f64()
            .is_some_and(|number| number.is_finite() && number != 0.0)
    })
}

fn evaluated_effect_color(effect: &EvaluatedEffect, name: &str, fallback: &str) -> [f32; 3] {
    let [red, green, blue, _] = evaluated_effect_rgba(effect, name, fallback);
    [red, green, blue]
}

fn evaluated_effect_rgba(effect: &EvaluatedEffect, name: &str, fallback: &str) -> [f32; 4] {
    let color = evaluated_effect_value(effect, name)
        .and_then(Value::as_str)
        .and_then(parse_qt_color)
        .or_else(|| parse_qt_color(fallback))
        .expect("built-in effect fallback colors are valid");
    let [red, green, blue, alpha] = color.to_srgba_unmultiplied();
    [
        f32::from(red) / 255.0,
        f32::from(green) / 255.0,
        f32::from(blue) / 255.0,
        f32::from(alpha) / 255.0,
    ]
}

fn layer_visual_effects(
    effects: &[EvaluatedEffect],
    relative_frame: i32,
    duration_frames: i32,
    fps: f64,
    native_definitions: &BTreeMap<String, NativeRenderDefinition>,
    unrouted: &mut Vec<String>,
) -> Vec<VisualEffect> {
    effects
        .iter()
        .filter_map(|effect| match effect.id.as_str() {
            id if native_definitions.contains_key(id) => {
                let definition = &native_definitions[id];
                let mut parameters = [[0.0; 4]; 16];
                for (index, name) in definition
                    .uniforms
                    .iter()
                    .enumerate()
                    .take(parameters.len())
                {
                    parameters[index] = native_parameter(effect, name);
                }
                Some(VisualEffect::Native {
                    package_id: definition.id.clone(),
                    shader_source: definition.shader_source.clone(),
                    mode: definition.mode,
                    parameters: Box::new(parameters),
                    time_seconds: relative_frame as f32 / fps.max(1.0) as f32,
                })
            }
            "fade" => {
                let fade_in = evaluated_effect_number(effect, "fadeIn", 0.0).clamp(0.0, 100.0);
                let fade_out = evaluated_effect_number(effect, "fadeOut", 0.0).clamp(0.0, 100.0);
                let fade_in_duration =
                    evaluated_effect_number(effect, "fadeInDuration", 30.0).clamp(1.0, 300.0);
                let fade_out_duration =
                    evaluated_effect_number(effect, "fadeOutDuration", 30.0).clamp(1.0, 300.0);
                let frame = relative_frame as f32;
                let duration = duration_frames as f32;
                let opacity = if fade_in > 0.0 && frame < fade_in_duration {
                    frame / fade_in_duration
                } else if fade_out > 0.0 && frame > duration - fade_out_duration {
                    (duration - frame) / fade_out_duration
                } else {
                    1.0
                };
                Some(VisualEffect::Fade { opacity })
            }
            "monochrome" => Some(VisualEffect::Monochrome {
                strength: evaluated_effect_number(effect, "strength", 100.0) / 100.0,
                preserve_luma: evaluated_effect_bool(effect, "preserveLuma", true),
                color: evaluated_effect_color(effect, "color", "#ffffff"),
            }),
            "aviutl_draw" => Some(VisualEffect::ExEditDraw {
                blend: evaluated_effect_number(effect, "blend", 0.0) as u8,
                alpha: evaluated_effect_number(effect, "alpha", 1.0).clamp(0.0, 1.0),
                first: evaluated_effect_bool(effect, "first", true),
                last: evaluated_effect_bool(effect, "last", true),
            }),
            "aviutl_blur" => Some(VisualEffect::ExEditBlur {
                radii: ["radiusX", "radiusY"]
                    .map(|key| evaluated_effect_number(effect, key, 5.0).clamp(0.0, 1000.0) as u32),
                glow: evaluated_effect_number(effect, "glow", 0.0).clamp(0.0, 60.0) as u32,
                fixed: evaluated_effect_bool(effect, "fixed", false),
            }),
            "aviutl_rgb_split" => Some(VisualEffect::ExEditRgbSplit {
                displacement: ["dx", "dy"]
                    .map(|k| evaluated_effect_number(effect, k, 0.0).clamp(-2000.0, 2000.0) as i32),
                strength: evaluated_effect_number(effect, "strength", 1.0).clamp(0.0, 1.0),
                mode: evaluated_effect_number(effect, "mode", 0.0) as u8,
            }),
            "aviutl_directional_blur" => Some(VisualEffect::ExEditDirectionalBlur {
                radius: evaluated_effect_number(effect, "radius", 20.0).clamp(0.0, 500.0) as u32,
                angle: evaluated_effect_number(effect, "angle", 50.0),
                fixed: evaluated_effect_bool(effect, "fixed", false),
            }),
            "aviutl_luma_key" => Some(VisualEffect::ExEditLumaKey {
                threshold: evaluated_effect_number(effect, "threshold", 2048.0),
                feather: evaluated_effect_number(effect, "feather", 512.0),
                mode: evaluated_effect_number(effect, "mode", 0.0) as u8,
            }),
            "aviutl_color_correction" => effect
                .params
                .get("coefficients")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .map(VisualEffect::ExEditColorCorrection),
            "color_correction" => Some(VisualEffect::ColorCorrection {
                brightness: evaluated_effect_number(effect, "brightness", 100.0) / 100.0 - 1.0,
                contrast: evaluated_effect_number(effect, "contrast", 100.0) / 100.0 - 1.0,
                hue_degrees: evaluated_effect_number(effect, "hue", 0.0),
                luminance: evaluated_effect_number(effect, "lightness", 100.0) / 100.0 - 1.0,
                saturation: evaluated_effect_number(effect, "saturation", 100.0) / 100.0 - 1.0,
                limited_range: evaluated_effect_bool(effect, "saturate", false),
            }),
            "extended_color_settings" => Some(VisualEffect::ExtendedColorSettings {
                red: evaluated_effect_number(effect, "red", 100.0).clamp(0.0, 200.0) / 100.0,
                green: evaluated_effect_number(effect, "green", 100.0).clamp(0.0, 200.0) / 100.0,
                blue: evaluated_effect_number(effect, "blue", 100.0).clamp(0.0, 200.0) / 100.0,
                hue_degrees: evaluated_effect_number(effect, "hue", 0.0).clamp(-180.0, 180.0),
                saturation: evaluated_effect_number(effect, "saturation", 100.0).clamp(0.0, 200.0)
                    / 100.0,
                value: evaluated_effect_number(effect, "value", 100.0).clamp(0.0, 200.0) / 100.0,
            }),
            "luminance_key" => Some(VisualEffect::LuminanceKey {
                threshold: evaluated_effect_number(effect, "threshold", 50.0).clamp(0.0, 100.0)
                    / 100.0,
                blend: evaluated_effect_number(effect, "blend", 10.0).clamp(0.0, 100.0) / 100.0,
                invert: evaluated_effect_bool(effect, "invert", false),
            }),
            "color_key" => Some(VisualEffect::ColorKey {
                color: evaluated_effect_color(effect, "keyColor", "#00ff00"),
                similarity: evaluated_effect_number(effect, "similarity", 40.0).clamp(0.0, 100.0)
                    / 100.0,
                blend: evaluated_effect_number(effect, "blend", 10.0).clamp(0.0, 100.0) / 100.0,
                invert: evaluated_effect_bool(effect, "invert", false),
            }),
            "chroma_key" => Some(VisualEffect::ChromaKey {
                hue: evaluated_effect_number(effect, "hue", 120.0) / 360.0,
                hue_range: evaluated_effect_number(effect, "hueRange", 30.0) / 360.0,
                similarity: evaluated_effect_number(effect, "similarity", 40.0) / 100.0,
                blend: evaluated_effect_number(effect, "blend", 10.0) / 100.0,
                invert: evaluated_effect_bool(effect, "invert", false),
            }),
            "specific_color_range" => Some(VisualEffect::SpecificColorRange {
                target_hue: evaluated_effect_number(effect, "targetHue", 120.0).clamp(0.0, 360.0)
                    / 360.0,
                hue_range: evaluated_effect_number(effect, "hueRange", 30.0).clamp(0.0, 180.0)
                    / 360.0,
                color: evaluated_effect_color(effect, "targetColor", "#ff0000"),
                strength: evaluated_effect_number(effect, "strength", 100.0).clamp(0.0, 100.0)
                    / 100.0,
            }),
            "aviutl_gradient" => effect
                .params
                .get("gradient")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .map(VisualEffect::ExEditGradient),
            "gradient" => Some(VisualEffect::Gradient {
                strength: evaluated_effect_number(effect, "strength", 100.0) / 100.0,
                center: [
                    evaluated_effect_number(effect, "centerX", 50.0) / 100.0,
                    evaluated_effect_number(effect, "centerY", 50.0) / 100.0,
                ],
                angle_degrees: evaluated_effect_number(effect, "angle", 0.0),
                width: evaluated_effect_number(effect, "width", 100.0) / 100.0,
                shape: evaluated_effect_number(effect, "shape", 0.0)
                    .round()
                    .clamp(0.0, 2.0) as u32,
                start_color: evaluated_effect_rgba(effect, "startColor", "#00000000"),
                end_color: evaluated_effect_rgba(effect, "endColor", "#ffffffff"),
            }),
            "flash" => Some(VisualEffect::Flash {
                intensity: evaluated_effect_number(effect, "intensity", 100.0).clamp(0.0, 200.0)
                    / 100.0,
                speed: evaluated_effect_number(effect, "speed", 50.0).clamp(0.0, 100.0) / 100.0,
                kind: evaluated_effect_number(effect, "type", 0.0)
                    .round()
                    .clamp(0.0, 2.0) as u32,
                frame: relative_frame as f32,
                color: evaluated_effect_color(effect, "color", "#ffffff"),
            }),
            "noise" => Some(VisualEffect::Noise {
                strength: evaluated_effect_number(effect, "strength", 30.0) / 100.0,
                seed: evaluated_effect_number(effect, "seed", 0.0),
                time: relative_frame as f32 * evaluated_effect_number(effect, "speed", 0.0) * 0.01,
            }),
            "vignette" => Some(VisualEffect::Vignette {
                radius: evaluated_effect_number(effect, "radius", 0.75),
                softness: evaluated_effect_number(effect, "softness", 0.45),
                amount: evaluated_effect_number(effect, "amount", 1.0),
            }),
            "light" => Some(VisualEffect::Light {
                kind: evaluated_effect_number(effect, "lightType", 0.0)
                    .round()
                    .clamp(0.0, 2.0) as u32,
                intensity: evaluated_effect_number(effect, "intensity", 100.0).clamp(0.0, 200.0)
                    / 100.0,
                radius: evaluated_effect_number(effect, "radius", 50.0).clamp(0.0, 100.0) / 100.0,
                position: [
                    evaluated_effect_number(effect, "x", 50.0).clamp(0.0, 100.0) / 100.0,
                    evaluated_effect_number(effect, "y", 50.0).clamp(0.0, 100.0) / 100.0,
                ],
                color: evaluated_effect_color(effect, "color", "#ffffff"),
            }),
            "mask" => Some(VisualEffect::Mask {
                kind: evaluated_effect_number(effect, "maskType", 0.0)
                    .round()
                    .clamp(0.0, 3.0) as u32,
                invert: evaluated_effect_bool(effect, "invertMask", false),
                strength: evaluated_effect_number(effect, "maskStrength", 100.0).clamp(0.0, 100.0)
                    / 100.0,
            }),
            "aviutl_invert" => Some(VisualEffect::ExEditInvert {
                flip_x: evaluated_effect_bool(effect, "flipX", false),
                flip_y: evaluated_effect_bool(effect, "flipY", false),
                luma: evaluated_effect_bool(effect, "luma", false),
                chroma: evaluated_effect_bool(effect, "chroma", false),
                alpha: evaluated_effect_bool(effect, "alpha", false),
            }),
            "aviutl_diagonal_clip" => Some(VisualEffect::ExEditDiagonalClip {
                center: [
                    evaluated_effect_number(effect, "centerX", 0.0),
                    evaluated_effect_number(effect, "centerY", 0.0),
                ],
                angle: evaluated_effect_number(effect, "angle", 0.0),
                width: evaluated_effect_number(effect, "width", 0.0),
                blur: evaluated_effect_number(effect, "blur", 1.0),
            }),
            "diagonal_clipping" => Some(VisualEffect::DiagonalClipping {
                center: [
                    evaluated_effect_number(effect, "centerX", 0.0),
                    evaluated_effect_number(effect, "centerY", 0.0),
                ],
                angle_degrees: evaluated_effect_number(effect, "angle", 0.0),
                width: evaluated_effect_number(effect, "width", 0.0),
                blur: evaluated_effect_number(effect, "blur", 0.0).max(0.0),
            }),
            "raster" => Some(VisualEffect::Raster {
                width: evaluated_effect_number(effect, "width", 10.0).clamp(1.0, 100.0),
                height: evaluated_effect_number(effect, "height", 10.0).clamp(1.0, 100.0),
                speed: evaluated_effect_number(effect, "speed", 0.0).clamp(-100.0, 100.0),
                angle_degrees: evaluated_effect_number(effect, "angle", 0.0).clamp(0.0, 360.0),
                frame: relative_frame as f32,
            }),
            "sharpen" => Some(VisualEffect::Sharpen {
                strength: evaluated_effect_number(effect, "strength", 50.0) / 100.0,
                range: evaluated_effect_number(effect, "range", 100.0) / 100.0,
            }),
            "emboss" => Some(VisualEffect::Emboss {
                width: evaluated_effect_number(effect, "width", 200.0) / 100.0,
                height: evaluated_effect_number(effect, "height", 200.0) / 100.0,
                angle_degrees: evaluated_effect_number(effect, "angle", 135.0),
                strength: evaluated_effect_number(effect, "strength", 100.0) / 100.0,
            }),
            "edge_detection" => Some(VisualEffect::EdgeDetection {
                strength: evaluated_effect_number(effect, "strength", 100.0) / 100.0,
                threshold: evaluated_effect_number(effect, "threshold", 20.0) / 255.0,
                luminance_edge: evaluated_effect_bool(effect, "luminanceEdge", true),
                alpha_edge: evaluated_effect_bool(effect, "alphaEdge", false),
                color: evaluated_effect_color(effect, "color", "#ffffff"),
            }),
            "blur" => Some(VisualEffect::Blur {
                size: evaluated_effect_number(effect, "size", 5.0).max(0.0),
                quality: evaluated_effect_number(effect, "quality", 1.0)
                    .round()
                    .clamp(1.0, 3.0),
            }),
            "border_blur" => Some(VisualEffect::BorderBlur {
                size: evaluated_effect_number(effect, "size", 5.0).max(0.0),
                aspect: evaluated_effect_number(effect, "aspect", 0.0).clamp(-100.0, 100.0),
                blur_alpha: evaluated_effect_bool(effect, "blur_alpha", true),
            }),
            "directional_blur" => Some(VisualEffect::DirectionalBlur {
                angle_degrees: evaluated_effect_number(effect, "angle", 0.0),
                length: evaluated_effect_number(effect, "length", 10.0).max(0.0),
                fixed_size: evaluated_effect_bool(effect, "fixedSize", false),
            }),
            "radial_blur" => Some(VisualEffect::RadialBlur {
                samples: evaluated_effect_number(effect, "samples", 10.0),
                strength: (evaluated_effect_number(effect, "strength", 0.1) * 2000.0).max(0.0),
                center: [
                    evaluated_effect_number(effect, "x", 0.0),
                    evaluated_effect_number(effect, "y", 0.0),
                ],
            }),
            "motion_blur" => Some(VisualEffect::MotionBlur {
                quality: evaluated_effect_number(effect, "quality", 16.0).clamp(1.0, 100.0),
                shutter_speed: evaluated_effect_number(effect, "shutterSpeed", 50.0)
                    .clamp(0.0, 100.0),
                velocity: [
                    evaluated_effect_number(effect, "velX", 0.0),
                    evaluated_effect_number(effect, "velY", 0.0),
                ],
                trail: evaluated_effect_bool(effect, "trail", false),
            }),
            "lens_blur" => Some(VisualEffect::LensBlur {
                radius: evaluated_effect_number(effect, "radius", 10.0).max(0.0),
                brightness: evaluated_effect_number(effect, "brightness", 0.0).max(0.0),
            }),
            "border" => Some(VisualEffect::Border {
                size: evaluated_effect_number(effect, "size", 3.0),
                blur: evaluated_effect_number(effect, "blur", 0.0),
                color: evaluated_effect_color(effect, "color", "#ff0000"),
            }),
            "diffuse_light" => Some(VisualEffect::DiffuseLight {
                strength: evaluated_effect_number(effect, "strength", 100.0).max(0.0) / 100.0,
                diffusion: evaluated_effect_number(effect, "diffusion", 10.0).max(0.0),
            }),
            "emission" => {
                let custom_color = evaluated_effect_value(effect, "color")
                    .and_then(Value::as_str)
                    .filter(|color| !color.is_empty())
                    .and_then(parse_qt_color)
                    .map(|color| {
                        let [red, green, blue, _] = color.to_srgba_unmultiplied();
                        [
                            f32::from(red) / 255.0,
                            f32::from(green) / 255.0,
                            f32::from(blue) / 255.0,
                        ]
                    });
                Some(VisualEffect::Emission {
                    strength: evaluated_effect_number(effect, "strength", 50.0) / 100.0,
                    diffusion: evaluated_effect_number(effect, "diffusion", 20.0) / 100.0,
                    threshold: evaluated_effect_number(effect, "threshold", 80.0) / 100.0,
                    color: custom_color.unwrap_or([0.0; 3]),
                    use_custom_color: custom_color.is_some(),
                })
            }
            "shadow" => Some(VisualEffect::Shadow {
                offset: [
                    evaluated_effect_number(effect, "x", 5.0),
                    evaluated_effect_number(effect, "y", 5.0),
                ],
                opacity: evaluated_effect_number(effect, "opacity", 80.0) / 100.0,
                diffusion: evaluated_effect_number(effect, "diffusion", 5.0) / 100.0,
                color: evaluated_effect_color(effect, "color", "#000000"),
            }),
            "glow" => Some(VisualEffect::Glow {
                intensity: evaluated_effect_number(effect, "intensity", 100.0).clamp(0.0, 200.0)
                    / 100.0,
                radius: evaluated_effect_number(effect, "radius", 10.0).clamp(0.0, 50.0),
                threshold: evaluated_effect_number(effect, "threshold", 50.0).clamp(0.0, 100.0)
                    / 100.0,
                color: evaluated_effect_color(effect, "color", "#ffffff"),
            }),
            "drop_shadow" => Some(VisualEffect::DropShadow {
                radius: evaluated_effect_number(effect, "radius", 10.0).max(0.0),
                offset: [
                    evaluated_effect_number(effect, "x", 5.0),
                    evaluated_effect_number(effect, "y", 5.0),
                ],
                strength: evaluated_effect_number(effect, "opacity", 100.0).clamp(0.0, 100.0)
                    / 100.0,
                color: evaluated_effect_rgba(effect, "color", "#80000000"),
            }),
            "chromatic_aberration" => Some(VisualEffect::ChromaticAberration {
                red_offset: [
                    evaluated_effect_number(effect, "redX", 5.0),
                    evaluated_effect_number(effect, "redY", 0.0),
                ],
                green_offset: [
                    evaluated_effect_number(effect, "greenX", 0.0),
                    evaluated_effect_number(effect, "greenY", 0.0),
                ],
                blue_offset: [
                    evaluated_effect_number(effect, "blueX", -5.0),
                    evaluated_effect_number(effect, "blueY", 0.0),
                ],
            }),
            "exo_color_shift" => {
                let [red, green, blue] = exo_color_shift_offsets(
                    evaluated_effect_number(effect, "width", 5.0),
                    evaluated_effect_number(effect, "angle", 0.0),
                    evaluated_effect_number(effect, "strength", 100.0),
                    evaluated_effect_number(effect, "shiftType", 0.0),
                );
                Some(VisualEffect::ChromaticAberration {
                    red_offset: red,
                    green_offset: green,
                    blue_offset: blue,
                })
            }
            "image_loop" => Some(VisualEffect::ImageLoop {
                count: [
                    evaluated_effect_number(effect, "countX", 2.0)
                        .round()
                        .max(1.0),
                    evaluated_effect_number(effect, "countY", 2.0)
                        .round()
                        .max(1.0),
                ],
                interval: [
                    evaluated_effect_number(effect, "intervalX", 0.0),
                    evaluated_effect_number(effect, "intervalY", 0.0),
                ],
                mirror: evaluated_effect_bool(effect, "mirror", false),
            }),
            "mirror" => Some(VisualEffect::Mirror {
                transparency: evaluated_effect_number(effect, "transparency", 50.0) / 100.0,
                decay: evaluated_effect_number(effect, "decay", 0.0) / 100.0,
                direction: evaluated_effect_number(effect, "direction", 0.0) as i32,
                center_offset: evaluated_effect_number(effect, "centerOffset", 0.0) / 100.0,
            }),
            "aviutl_mosaic" => Some(VisualEffect::ExEditMosaic {
                size: evaluated_effect_number(effect, "size", 12.0).clamp(1.0, 2000.0) as u32,
                tile: evaluated_effect_bool(effect, "tile", false),
            }),
            "mosaic" => Some(VisualEffect::Mosaic {
                size: evaluated_effect_number(effect, "size", 10.0).max(1.0),
            }),
            "polar_transform" => Some(VisualEffect::PolarTransform {
                center: [
                    evaluated_effect_number(effect, "centerX", 50.0).clamp(0.0, 100.0) / 100.0,
                    evaluated_effect_number(effect, "centerY", 50.0).clamp(0.0, 100.0) / 100.0,
                ],
                scale: evaluated_effect_number(effect, "scale", 100.0).clamp(10.0, 200.0) / 100.0,
                angle_offset_degrees: evaluated_effect_number(effect, "angleOffset", 0.0)
                    .clamp(0.0, 360.0),
            }),
            "ripple" => Some(VisualEffect::Ripple {
                amplitude: evaluated_effect_number(effect, "amplitude", 10.0).clamp(0.0, 100.0)
                    / 100.0,
                frequency: evaluated_effect_number(effect, "frequency", 5.0).clamp(1.0, 50.0),
                speed: evaluated_effect_number(effect, "speed", 1.0).clamp(-10.0, 10.0),
                center: [
                    evaluated_effect_number(effect, "centerX", 50.0).clamp(0.0, 100.0) / 100.0,
                    evaluated_effect_number(effect, "centerY", 50.0).clamp(0.0, 100.0) / 100.0,
                ],
                frame: relative_frame as f32,
            }),
            "exo_ripple" => Some(VisualEffect::ExoRipple {
                center: [
                    evaluated_effect_number(effect, "centerX", 0.0),
                    evaluated_effect_number(effect, "centerY", 0.0),
                ],
                wavelength: evaluated_effect_number(effect, "wavelength", 30.0),
                amplitude: evaluated_effect_number(effect, "amplitude", 15.0),
                speed: evaluated_effect_number(effect, "speed", 150.0),
                time: evaluated_effect_number(effect, "time", relative_frame as f32)
                    / fps.max(1.0) as f32,
            }),
            "vibration" => Some(VisualEffect::Vibration {
                strength: [
                    evaluated_effect_number(effect, "x", 10.0),
                    evaluated_effect_number(effect, "y", 10.0),
                ],
                time: relative_frame as f32 * evaluated_effect_number(effect, "speed", 20.0) / 10.0
                    + evaluated_effect_number(effect, "seed", 0.0),
            }),
            "displacement_map" => Some(VisualEffect::DisplacementMap {
                intensity: evaluated_effect_number(effect, "intensity", 10.0).clamp(0.0, 100.0)
                    / 100.0,
                kind: evaluated_effect_number(effect, "mapType", 0.0)
                    .round()
                    .clamp(0.0, 3.0) as u32,
                scale: [
                    evaluated_effect_number(effect, "scaleX", 100.0).clamp(10.0, 200.0) / 100.0,
                    evaluated_effect_number(effect, "scaleY", 100.0).clamp(10.0, 200.0) / 100.0,
                ],
            }),
            "glitch" => Some(VisualEffect::Glitch {
                scanline_intensity: evaluated_effect_number(effect, "scanlineIntensity", 0.3),
                color_shift: evaluated_effect_number(effect, "colorShift", 2.0),
                noise_amount: evaluated_effect_number(effect, "noiseAmount", 0.1),
                speed: evaluated_effect_number(effect, "speed", 1.0),
                frame: relative_frame as f32,
            }),
            "pixelsorter" => Some(VisualEffect::PixelSorter {
                block_size: evaluated_effect_number(effect, "blockSize", 24.0),
                min_luma: evaluated_effect_number(effect, "minLuma", 0.15),
                max_luma: evaluated_effect_number(effect, "maxLuma", 0.9),
                mix_amount: evaluated_effect_number(effect, "mix", 1.0),
                direction: evaluated_effect_number(effect, "direction", 0.0) as i32,
                reverse: evaluated_effect_bool(effect, "reverse", false),
            }),
            // The Qt catalog wrapper does not provide blend_layer.comp's required background
            // texture, so ComputeRenderNode displays its unchanged input fallback. Actual layer
            // and frame-buffer blending is handled by the compositor instead.
            "blend_layer" => None,
            id => {
                if !DEFERRED_EFFECT_IDS.contains(&id) {
                    unrouted.push(id.to_owned());
                }
                None
            }
        })
        .collect()
}

/// The core bake or compositor handles these outside the visual-effect pass.
const DEFERRED_EFFECT_IDS: [&str; 6] = [
    "blend_layer",
    "clipping",
    "transform",
    "aviutl_anm_script",
    "exo_rotation",
    "exo_zoom",
];

fn native_parameter(effect: &EvaluatedEffect, name: &str) -> [f32; 4] {
    let Some(value) = evaluated_effect_value(effect, name).map(value_payload) else {
        return [0.0; 4];
    };
    if let Some(value) = value.as_f64().filter(|value| value.is_finite()) {
        return [value as f32, 0.0, 0.0, 0.0];
    }
    if let Some(value) = value.as_bool() {
        return [f32::from(u8::from(value)), 0.0, 0.0, 0.0];
    }
    if let Some(color) = value.as_str().and_then(parse_qt_color) {
        let [red, green, blue, alpha] = color.to_srgba_unmultiplied();
        return [
            f32::from(red) / 255.0,
            f32::from(green) / 255.0,
            f32::from(blue) / 255.0,
            f32::from(alpha) / 255.0,
        ];
    }
    if let Some(values) = value.as_array() {
        let mut parameter = [0.0; 4];
        for (target, value) in parameter.iter_mut().zip(values) {
            *target = value
                .as_f64()
                .filter(|value| value.is_finite())
                .unwrap_or_default() as f32;
        }
        return parameter;
    }
    [0.0; 4]
}

fn value_payload(value: &serde_json::Value) -> &serde_json::Value {
    value
        .as_object()
        .filter(|object| object.contains_key("$aviqtlType"))
        .and_then(|object| object.get("value"))
        .unwrap_or(value)
}

fn effect_number(layer: &RenderLayerPlan, effect_id: &str, name: &str) -> f32 {
    effect_value(layer, effect_id, name)
        .and_then(serde_json::Value::as_f64)
        .filter(|value| value.is_finite())
        .unwrap_or(0.0) as f32
}

fn effect_bool(layer: &RenderLayerPlan, effect_id: &str, name: &str) -> bool {
    effect_bool_or(layer, effect_id, name, false)
}

fn effect_bool_or(layer: &RenderLayerPlan, effect_id: &str, name: &str, fallback: bool) -> bool {
    let Some(value) = effect_value(layer, effect_id, name) else {
        return fallback;
    };
    value.as_bool().unwrap_or_else(|| {
        value
            .as_f64()
            .is_some_and(|value| value.is_finite() && value != 0.0)
    })
}

fn layer_blend_mode(layer: &RenderLayerPlan) -> BlendMode {
    effect_value(layer, "transform", "blendMode")
        .and_then(serde_json::Value::as_str)
        .map_or(BlendMode::Normal, BlendMode::from_aviqtl_name)
}

fn layer_crop(layer: &RenderLayerPlan) -> LayerCrop {
    LayerCrop {
        top: effect_number(layer, "clipping", "top"),
        bottom: effect_number(layer, "clipping", "bottom"),
        left: effect_number(layer, "clipping", "left"),
        right: effect_number(layer, "clipping", "right"),
        recenter: effect_bool(layer, "clipping", "center"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freya_nle_core::api::TimelineState;
    use serde_json::json;
    use std::collections::BTreeSet;
    use std::fs;

    fn document(value: serde_json::Value) -> ProjectDocument {
        let bytes = serde_json::to_vec(&value).expect("preview fixture serializes");
        TimelineState::from_json(&bytes)
            .expect("preview fixture parses")
            .snapshot()
    }

    #[test]
    fn exhausted_script_allowance_is_surfaced_to_the_export_gate() {
        let document = document(json!({
            "version": 3,
            "scenes": [{"id": 1, "name": "Root", "duration": 30}],
            "clips": [{
                "id": 1, "sceneId": 1, "type": "rect", "start": 0, "duration": 30,
                "layer": 0, "effects": [
                    {"id": "aviutl_anm_script",
                     "params": {"scriptBody": "while true do end"}},
                    {"id": "rect", "params": {"sizeW": 20, "sizeH": 20}}
                ]
            }]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        let planned = planner.build(&document, 1, 0).expect("scene plans");
        assert!(
            planned
                .omitted_animation
                .iter()
                .any(|reason| reason.contains("shared frame script allowance")),
            "{:?}",
            planned.omitted_animation
        );
    }

    #[test]
    fn replacement_frame_buffers_remove_replaced_lower_sources() {
        for replace_below in [false, true] {
            let document = document(json!({
                "version": 3,
                "scenes": [{"id": 1, "name": "Root", "duration": 30}],
                "clips": [
                    {"id": 1, "sceneId": 1, "type": "rect", "start": 0, "duration": 30,
                     "layer": 0, "effects": [{"id": "rect", "params": {"sizeW": 20, "sizeH": 20}}]},
                    {"id": 2, "sceneId": 1, "type": "frame_buffer", "start": 0, "duration": 30,
                     "layer": 1, "effects": [
                         {"id": "frame_buffer", "params": {"replaceBelow": replace_below}},
                         {"id": "monochrome", "params": {"strength": 100.0}}
                     ]}
                ]
            }));
            let mut planner = PreviewPlanner::new(&document, None);
            let planned = planner.build(&document, 1, 0).expect("scene plans");
            if replace_below {
                assert_eq!(planned.scene.layers.len(), 1);
                let PreviewContent::Scene { scene } = &planned.scene.layers[0].content else {
                    panic!("replacement buffer should contain a captured scene");
                };
                assert_eq!(
                    scene.layers.len(),
                    1,
                    "the captured lower source is preserved"
                );
            } else {
                assert_eq!(planned.scene.layers.len(), 2);
            }
        }
    }

    #[test]
    fn frame_buffer_captures_keep_clipping_masks() {
        let document = document(json!({
            "version": 3,
            "scenes": [{"id": 1, "name": "Root", "duration": 30}],
            "clips": [
                {"id": 1, "sceneId": 1, "type": "rect", "start": 0, "duration": 30,
                 "layer": 0, "effects": [{"id": "rect", "params": {"sizeW": 20, "sizeH": 20}}]},
                {"id": 2, "sceneId": 1, "type": "rect", "start": 0, "duration": 30,
                 "layer": 1, "clipByUpperObject": true,
                 "effects": [{"id": "rect", "params": {"sizeW": 20, "sizeH": 20}}]},
                {"id": 3, "sceneId": 1, "type": "frame_buffer", "start": 0, "duration": 30,
                 "layer": 2, "effects": [
                     {"id": "frame_buffer", "params": {"replaceBelow": true}},
                     {"id": "monochrome", "params": {"strength": 100.0}}
                 ]}
            ]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        let planned = planner.build(&document, 1, 0).expect("scene plans");
        let PreviewContent::Scene { scene } = &planned.scene.layers[0].content else {
            panic!("replacement buffer should contain a captured scene");
        };
        let clipped = scene
            .layers
            .iter()
            .find(|layer| layer.clip_id == 2)
            .expect("clipped source was captured");
        assert!(
            clipped.mask.is_some(),
            "the capture must keep the clipping mask"
        );
    }

    #[test]
    fn plans_are_lazy_include_nested_scenes_and_invalidate_after_edits() {
        let mut document = document(json!({
            "version": 3,
            "scenes": [
                {"id": 1, "name": "Root", "duration": 300},
                {"id": 2, "name": "Child", "duration": 300},
                {"id": 3, "name": "Unopened", "duration": 300}
            ],
            "clips": [
                {"id": 1, "sceneId": 1, "type": "scene", "start": 0, "duration": 60,
                 "effects": [{"id": "scene", "params": {"targetSceneId": 2}}]},
                {"id": 2, "sceneId": 2, "type": "rect", "start": 0, "duration": 60,
                 "effects": [{"id": "rect", "params": {"sizeW": 20, "sizeH": 20}}]}
            ]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        assert!(planner.plans.is_empty());
        let planned = planner.build(&document, 1, 0).unwrap();
        assert_eq!(planner.plans.keys().copied().collect::<Vec<_>>(), [1, 2]);
        let PreviewContent::Scene { scene } = &planned.scene.layers[0].content else {
            panic!("child scene should be planned");
        };
        assert_eq!(scene.layers.len(), 1);

        document.clips[1].start = 200;
        planner.rebuild(&document, None);
        assert!(planner.plans.is_empty());
        let planned = planner.build(&document, 1, 0).unwrap();
        let PreviewContent::Scene { scene } = &planned.scene.layers[0].content else {
            panic!("child scene should still be planned");
        };
        assert!(scene.layers.is_empty());
        assert_eq!(planner.plans.len(), 2);
        assert!(planner.build(&document, 3, 0).is_some());
        assert_eq!(planner.plans.len(), 3);
    }

    fn catalog_entries(directory: &str) -> Vec<(String, BTreeMap<String, Value>)> {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(directory);
        let mut paths = fs::read_dir(&directory)
            .unwrap_or_else(|error| panic!("read {}: {error}", directory.display()))
            .map(|entry| entry.expect("catalog entry").path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect::<Vec<_>>();
        paths.sort();
        paths
            .into_iter()
            .map(|path| {
                let value: Value = serde_json::from_slice(
                    &fs::read(&path)
                        .unwrap_or_else(|error| panic!("read {}: {error}", path.display())),
                )
                .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()));
                let id = value["id"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{} has a string id", path.display()))
                    .to_owned();
                let params =
                    serde_json::from_value(value["params"].clone()).unwrap_or_else(|error| {
                        panic!("parse params from {}: {error}", path.display())
                    });
                (id, params)
            })
            .collect()
    }

    #[test]
    fn an_object_type_missing_from_the_catalog_is_reported_once() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 60.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 300}],
            "clips": [{
                "id": 10,
                "sceneId": 1,
                "type": "ghost_object",
                "start": 0,
                "duration": 60,
                "layer": 1,
                "effects": [{"id": "ghost_object", "params": {}}]
            }]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        planner.set_known_objects(["rect".to_owned(), "text".to_owned()]);
        let planned = planner.build(&document, 1, 0).expect("scene plans");
        assert!(
            planned
                .warnings
                .iter()
                .any(|warning| warning.contains("ghost_object")
                    && warning.contains("not in the catalog")),
            "{:?}",
            planned.warnings
        );

        // Without a catalog the planner cannot tell a missing object from an
        // unloaded one, so it stays quiet.
        let mut bare = PreviewPlanner::new(&document, None);
        let planned = bare.build(&document, 1, 0).expect("scene plans");
        assert!(planned.warnings.is_empty(), "{:?}", planned.warnings);
    }

    #[test]
    fn an_effect_without_a_renderer_is_reported_instead_of_dropped_silently() {
        let mut unrouted = Vec::new();
        let effects = layer_visual_effects(
            &[EvaluatedEffect {
                effect_index: 0,
                id: "not.a.real.effect".to_owned(),
                params: BTreeMap::new(),
                group_source: None,
            }],
            0,
            60,
            60.0,
            &BTreeMap::new(),
            &mut unrouted,
        );
        assert!(effects.is_empty());
        assert_eq!(unrouted, vec!["not.a.real.effect".to_owned()]);

        // Transform, crop, and blending belong to the compositor, not this pass.
        let mut deferred = Vec::new();
        layer_visual_effects(
            &["transform", "clipping", "blend_layer"]
                .into_iter()
                .enumerate()
                .map(|(index, id)| EvaluatedEffect {
                    effect_index: index,
                    id: id.to_owned(),
                    params: BTreeMap::new(),
                    group_source: None,
                })
                .collect::<Vec<_>>(),
            0,
            60,
            60.0,
            &BTreeMap::new(),
            &mut deferred,
        );
        assert!(deferred.is_empty());
    }

    #[test]
    fn every_effect_catalog_entry_has_an_explicit_preview_route() {
        let entries = catalog_entries("catalog/effects");
        assert_eq!(
            entries.len(),
            49,
            "new Qt effects require an explicit route"
        );

        let special_routes = BTreeSet::from([
            "blend_layer",
            "clipping",
            "transform",
            "exo_rotation",
            "exo_zoom",
        ]);
        for (id, params) in &entries {
            let effects = layer_visual_effects(
                &[EvaluatedEffect {
                    effect_index: 0,
                    id: id.clone(),
                    params: params.clone(),
                    group_source: None,
                }],
                12,
                120,
                60.0,
                &BTreeMap::new(),
                &mut Vec::new(),
            );
            if special_routes.contains(id.as_str()) {
                assert!(
                    effects.is_empty(),
                    "{id} is handled outside the visual-effect pass"
                );
            } else {
                assert_eq!(
                    effects.len(),
                    1,
                    "Qt effect {id} has no preview implementation"
                );
            }
        }

        let document = document(json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 60.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 300}],
            "clips": [{
                "id": 1,
                "sceneId": 1,
                "type": "rect",
                "start": 0,
                "duration": 120,
                "layer": 0,
                "effects": [
                    {"id": "transform", "params": {"blendMode": "乗算"}},
                    {"id": "clipping", "params": {"top": 1, "bottom": 2, "left": 3, "right": 4, "center": true}},
                    {"id": "blend_layer", "params": {"blendMode": 3, "opacityValue": 0.5}},
                    {"id": "rect", "params": {"sizeW": 20, "sizeH": 20}}
                ]
            }]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        let planned = planner.build(&document, 1, 0).expect("special routes plan");
        let layer = &planned.scene.layers[0];
        assert_eq!(layer.blend_mode, BlendMode::Multiply);
        assert_eq!(
            layer.crop,
            LayerCrop {
                top: 1.0,
                bottom: 2.0,
                left: 3.0,
                right: 4.0,
                recenter: true,
            }
        );
        assert!(
            layer.effects.is_empty(),
            "blend_layer is compositor-owned by design"
        );
    }

    #[test]
    fn native_objects_plan_a_transparent_canvas_and_evaluated_shader_parameters() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 640, "height": 360, "fps": 50.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 100, "width": 640, "height": 360, "fps": 50.0}],
            "clips": [{
                "id": 1,
                "sceneId": 1,
                "type": "object.native",
                "start": 0,
                "duration": 100,
                "layer": 0,
                "effects": [{
                    "id": "object.native",
                    "name": "Native object",
                    "enabled": true,
                    "params": {"amount": 0.75, "tint": "#80402010", "opacity": 0.5},
                    "keyframes": {
                        "amount": [
                            {"frame": 0, "value": 0.0},
                            {"frame": 50, "value": 1.0}
                        ]
                    }
                }]
            }]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        planner.set_native_definitions([NativeRenderDefinition {
            id: "object.native".to_owned(),
            kind: "object".to_owned(),
            uniforms: [
                "amount", "tint", "extra0", "extra1", "extra2", "extra3", "extra4", "extra5",
                "extra6", "extra7", "extra8", "extra9", "extra10", "extra11", "extra12", "extra13",
                "extra14",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            shader_source: std::sync::Arc::from("fn aviqtl_effect() {}"),
            mode: freya_nle_render::NativeEffectMode::Fragment,
        }]);

        let planned = planner
            .build(&document, 1, 25)
            .expect("native object plans");

        assert!(matches!(
            planned.scene.layers[0].content,
            PreviewContent::NativeCanvas {
                width: 640,
                height: 360
            }
        ));
        assert_eq!(planned.scene.layers[0].transform.opacity, 0.5);
        let VisualEffect::Native {
            parameters,
            time_seconds,
            ..
        } = &planned.scene.layers[0].effects[0]
        else {
            panic!("native object uses its package shader");
        };
        assert_eq!(parameters[0], [0.5, 0.0, 0.0, 0.0]);
        assert_eq!(
            parameters[1],
            [64.0 / 255.0, 32.0 / 255.0, 16.0 / 255.0, 128.0 / 255.0]
        );
        assert_eq!(*time_seconds, 0.5);
    }

    #[test]
    fn native_effects_process_existing_layer_content() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 320, "height": 180, "fps": 25.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 100, "width": 320, "height": 180, "fps": 25.0}],
            "clips": [{
                "id": 1,
                "sceneId": 1,
                "type": "rect",
                "start": 0,
                "duration": 100,
                "layer": 0,
                "effects": [
                    {"id": "rect", "name": "Rectangle", "enabled": true, "params": {}},
                    {"id": "effect.native", "name": "Native effect", "enabled": true, "params": {"enabled": true}}
                ]
            }]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        planner.set_native_definitions([NativeRenderDefinition {
            id: "effect.native".to_owned(),
            kind: "effect".to_owned(),
            uniforms: vec!["enabled".to_owned()],
            shader_source: std::sync::Arc::from("fn aviqtl_effect() {}"),
            mode: freya_nle_render::NativeEffectMode::Fragment,
        }]);

        let planned = planner
            .build(&document, 1, 25)
            .expect("native effect plans");

        assert!(matches!(
            planned.scene.layers[0].content,
            PreviewContent::Shape { .. }
        ));
        let native = planned.scene.layers[0]
            .effects
            .iter()
            .find(|effect| matches!(effect, VisualEffect::Native { .. }))
            .expect("native effect is attached to the shape");
        let VisualEffect::Native {
            parameters,
            time_seconds,
            ..
        } = native
        else {
            unreachable!();
        };
        assert_eq!(parameters[0], [1.0, 0.0, 0.0, 0.0]);
        assert_eq!(*time_seconds, 1.0);
    }

    #[test]
    fn compute_native_definitions_keep_their_dispatch_shape() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 320, "height": 180, "fps": 25.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 100, "width": 320, "height": 180, "fps": 25.0}],
            "clips": [{
                "id": 1,
                "sceneId": 1,
                "type": "rect",
                "start": 0,
                "duration": 100,
                "layer": 0,
                "effects": [
                    {"id": "rect", "name": "Rectangle", "enabled": true, "params": {}},
                    {"id": "effect.compute", "name": "Compute", "enabled": true, "params": {"amount": 0.5}}
                ]
            }]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        planner.set_native_definitions([NativeRenderDefinition {
            id: "effect.compute".to_owned(),
            kind: "effect".to_owned(),
            uniforms: vec!["amount".to_owned()],
            shader_source: std::sync::Arc::from(
                "@compute @workgroup_size(16, 8, 1) fn aviqtl_main() {}",
            ),
            mode: freya_nle_render::NativeEffectMode::Compute {
                workgroup: [16, 8],
                dispatch: 1,
            },
        }]);

        let planned = planner
            .build(&document, 1, 25)
            .expect("compute effect plans");
        let native = planned.scene.layers[0]
            .effects
            .iter()
            .find(|effect| matches!(effect, VisualEffect::Native { .. }))
            .expect("compute effect is attached");
        let VisualEffect::Native {
            mode, parameters, ..
        } = native
        else {
            unreachable!();
        };
        assert_eq!(
            *mode,
            freya_nle_render::NativeEffectMode::Compute {
                workgroup: [16, 8],
                dispatch: 1,
            }
        );
        assert_eq!(parameters[0], [0.5, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn every_object_catalog_entry_reaches_its_production_render_route() {
        let entries = catalog_entries("catalog/objects");
        assert_eq!(
            entries.len(),
            17,
            "new Qt objects require an explicit route"
        );
        let ids = entries
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            ids,
            BTreeSet::from([
                "GroupControl",
                "audio",
                "camera_control",
                "counter",
                "flare",
                "frame_buffer",
                "image",
                "lens_flare_object",
                "pie_shape",
                "polygon_shape",
                "radial_lines",
                "rect",
                "scene",
                "star",
                "text",
                "track_line",
                "video",
            ])
        );

        for (id, mut params) in entries {
            if id == "scene" {
                params.insert("targetSceneId".to_owned(), json!(2));
            }
            if id == "image" || id == "video" {
                params.insert("path".to_owned(), json!("catalog-placeholder.png"));
            }
            if id == "GroupControl" {
                params.insert("x".to_owned(), json!(25));
            }
            let mut clips = vec![json!({
                "id": 1,
                "sceneId": 1,
                "type": id,
                "start": 0,
                "duration": 120,
                "layer": 0,
                "effects": [{"id": id, "params": params}]
            })];
            if id == "GroupControl" {
                clips.push(json!({
                    "id": 2,
                    "sceneId": 1,
                    "type": "rect",
                    "start": 0,
                    "duration": 120,
                    "layer": 1,
                    "effects": [{"id": "rect", "params": {"sizeW": 20, "sizeH": 20}}]
                }));
            }
            let document = document(json!({
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60.0, "sampleRate": 48000},
                "scenes": [
                    {"id": 1, "name": "Root", "duration": 300},
                    {"id": 2, "name": "Nested", "duration": 300}
                ],
                "clips": clips
            }));
            let mut planner = PreviewPlanner::new(&document, None);
            let planned = planner
                .build(&document, 1, 0)
                .unwrap_or_else(|| panic!("Qt object {id} plans"));

            match id.as_str() {
                "audio" => {
                    assert_eq!(planned.audio.len(), 1, "audio reaches the audio plan");
                    assert!(planned.scene.layers.is_empty());
                }
                "camera_control" => {
                    assert!(
                        planned.scene.camera.is_some(),
                        "camera reaches the scene camera"
                    );
                    assert!(planned.scene.layers.is_empty());
                }
                "GroupControl" => {
                    assert_eq!(planned.scene.layers.len(), 1);
                    assert_eq!(planned.scene.layers[0].clip_id, 2);
                    assert_eq!(planned.scene.layers[0].transform.x, 25.0);
                }
                "image" | "video" => assert!(matches!(
                    planned.scene.layers[0].content,
                    PreviewContent::Media { .. }
                )),
                "text" | "counter" => assert!(matches!(
                    planned.scene.layers[0].content,
                    PreviewContent::Text { .. }
                )),
                "rect" | "polygon_shape" | "pie_shape" => assert!(matches!(
                    planned.scene.layers[0].content,
                    PreviewContent::Shape { .. }
                )),
                "track_line" | "star" | "radial_lines" | "flare" | "lens_flare_object" => {
                    assert!(matches!(
                        planned.scene.layers[0].content,
                        PreviewContent::Procedural { .. }
                    ))
                }
                "scene" | "frame_buffer" => assert!(matches!(
                    planned.scene.layers[0].content,
                    PreviewContent::Scene { .. }
                )),
                _ => unreachable!("catalog id set is asserted above"),
            }
        }
    }

    #[test]
    fn nested_audio_preserves_timebase_and_instance_identity() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 320, "height": 180, "fps": 60.0, "sampleRate": 48000},
            "scenes": [
                {"id": 1, "name": "Root", "fps": 60.0, "duration": 300},
                {"id": 2, "name": "Child", "fps": 30.0, "duration": 90}
            ],
            "clips": [
                {"id": 1, "sceneId": 1, "type": "scene", "start": 0, "duration": 120, "layer": 1,
                 "effects": [{"id": "scene", "params": {"targetSceneId": 2, "speed": 1.5, "offset": 10}}]},
                {"id": 2, "sceneId": 1, "type": "scene", "start": 0, "duration": 120, "layer": 2,
                 "effects": [{"id": "scene", "params": {"targetSceneId": 2, "speed": 1.0, "offset": 20}}]},
                {"id": 3, "sceneId": 2, "type": "audio", "start": 0, "duration": 90, "layer": 1,
                 "effects": [{"id": "audio", "params": {"path": "voice.wav"}}]}
            ]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        let planned = planner.build(&document, 1, 40).unwrap();
        assert_eq!(planned.audio.len(), 2);
        let first = planned.audio[0].nested_timing.unwrap();
        let second = planned.audio[1].nested_timing.unwrap();
        assert_ne!(first.instance_key, second.instance_key);
        assert_eq!((first.frame, first.fps, first.rate), (40.0, 30.0, 1.5));
        assert_eq!((second.frame, second.fps, second.rate), (40.0, 30.0, 1.0));
        let planned = planner.build(&document, 1, 119).unwrap();
        assert_eq!(planned.audio.len(), 1, "past the child duration is silent");
    }

    #[test]
    fn nested_audio_switches_clips_within_a_parent_frame() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 320, "height": 180, "fps": 60.0, "sampleRate": 48000},
            "scenes": [
                {"id": 1, "name": "Root", "fps": 60.0, "duration": 10},
                {"id": 2, "name": "Child", "fps": 120.0, "duration": 10}
            ],
            "clips": [
                {"id": 1, "sceneId": 1, "type": "scene", "start": 0, "duration": 10, "layer": 1,
                 "effects": [{"id": "scene", "params": {"targetSceneId": 2}}]},
                {"id": 2, "sceneId": 2, "type": "audio", "start": 0, "duration": 1, "layer": 1,
                 "effects": [{"id": "audio", "params": {"path": "first.wav"}}]},
                {"id": 3, "sceneId": 2, "type": "audio", "start": 1, "duration": 1, "layer": 1,
                 "effects": [{"id": "audio", "params": {"path": "second.wav"}}]}
            ]
        }));
        let planned = PreviewPlanner::new(&document, None)
            .build(&document, 1, 0)
            .unwrap();
        assert_eq!(planned.audio.len(), 2);
        assert_eq!(
            planned
                .audio
                .iter()
                .map(|plan| plan.clip_id)
                .collect::<Vec<_>>(),
            [2, 3]
        );
        let first = planned.audio[0].nested_timing.unwrap();
        let second = planned.audio[1].nested_timing.unwrap();
        assert_eq!(
            (first.start_fraction, first.end_fraction, first.frame),
            (0.0, 0.5, 0.0)
        );
        assert_eq!(
            (second.start_fraction, second.end_fraction, second.frame),
            (0.5, 1.0, 1.0)
        );
    }

    #[test]
    fn nested_audio_composes_two_scene_rates_and_clips_child_end() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 320, "height": 180, "fps": 60.0, "sampleRate": 48000},
            "scenes": [
                {"id": 1, "name": "Root", "fps": 60.0, "duration": 10},
                {"id": 2, "name": "Middle", "fps": 30.0, "duration": 10},
                {"id": 3, "name": "Leaf", "fps": 120.0, "duration": 1}
            ],
            "clips": [
                {"id": 1, "sceneId": 1, "type": "scene", "start": 0, "duration": 10, "layer": 1,
                 "effects": [{"id": "scene", "params": {"targetSceneId": 2, "speed": 2.0}}]},
                {"id": 2, "sceneId": 2, "type": "scene", "start": 0, "duration": 10, "layer": 1,
                 "effects": [{"id": "scene", "params": {"targetSceneId": 3, "speed": 0.5}}]},
                {"id": 3, "sceneId": 3, "type": "audio", "start": 0, "duration": 1, "layer": 1,
                 "effects": [{"id": "audio", "params": {"path": "leaf.wav"}}]}
            ]
        }));
        let planned = PreviewPlanner::new(&document, None)
            .build(&document, 1, 0)
            .unwrap();
        assert_eq!(planned.audio.len(), 1);
        let timing = planned.audio[0].nested_timing.unwrap();
        assert_eq!(
            (
                timing.fps,
                timing.rate,
                timing.start_fraction,
                timing.end_fraction
            ),
            (120.0, 1.0, 0.0, 0.5)
        );
    }

    #[test]
    fn empty_scene_keeps_project_dimensions_and_has_no_layers() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 60.0, "sampleRate": 48000},
            "scenes": [{
                "id": 1,
                "name": "Root",
                "width": 1280,
                "height": 720,
                "fps": 30.0,
                "duration": 300
            }],
            "clips": []
        }));
        let mut planner = PreviewPlanner::new(&document, None);

        let planned = planner.build(&document, 1, 0).expect("scene plans");

        assert_eq!((planned.scene.width, planned.scene.height), (1280, 720));
        assert!(planned.scene.layers.is_empty());
        assert!(planned.audio.is_empty());
        assert!(planned.warnings.is_empty());
    }

    #[test]
    fn a_text_script_can_stretch_and_pivot_the_layer() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 10.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 300}],
            "clips": [{
                "id": 1,
                "sceneId": 1,
                "type": "text",
                "start": 0,
                "duration": 120,
                "layer": 0,
                "effects": [
                    {"id": "text", "params": {"text": "<?obj.aspect=0.5?><?obj.cx=40?>"}},
                    {"id": "transform", "params": {"x": 10, "aspect": 0, "cx": 0}}
                ]
            }]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        let planned = planner.build(&document, 1, 0).expect("scene plans");
        let transform = planned.scene.layers[0].transform;
        // The script writes reach the layer transform the compositor consumes.
        assert_eq!(transform.aspect, 0.5);
        assert_eq!(transform.pivot_x, 40.0);
        assert_eq!(transform.x, 10.0, "the object's own x is untouched");
    }

    /// The plan and the compositor have to agree about units, on every field.
    ///
    /// `EvaluatedTransform` (core) and `LayerTransform` (render) are separate
    /// structs joined only by the field-by-field copy in `build_scene`. A unit
    /// or default that differs between them is invisible to both crates' own
    /// tests — `aspect` arrived as 100 from the plan and the compositor read it
    /// as a ratio, stretching every object 101x wide while every test passed.
    ///
    /// This drives the real pipeline with an object that sets nothing, so the
    /// value each field reaches the compositor with is the plan's default, and
    /// asserts it equals the compositor's own default. A field whose defaults
    /// legitimately differ has to be named here, with the reason.
    #[test]
    fn a_script_object_plan_reaches_the_preview_with_its_frame_context() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 640, "height": 360, "fps": 30.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 60}],
            "clips": [{
                "id": 7,
                "sceneId": 1,
                "type": "aviutl_script",
                "start": 0,
                "duration": 30,
                "layer": 2,
                "effects": [
                    {"id": "transform", "params": {"x": 12, "y": -8}},
                    {"id": "aviutl_script", "params": {
                        "scriptBody": "obj.load(\"figure\",\"円\",0xffffff,20)",
                        "exoScript": "dot",
                        "exoTracks": {"track0": "4"},
                        "exoChecks": {"check0": "1"}
                    }}
                ]
            }]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        planner.set_known_objects(["rect".to_owned(), "text".to_owned()]);
        let planned = planner.build(&document, 1, 5).expect("scene plans");
        assert!(planned.warnings.is_empty(), "{:?}", planned.warnings);
        let layer = &planned.scene.layers[0];
        // The placement is the object's own transform; the script content carries the
        // body and the frame's parameter values.
        assert_eq!((layer.transform.x, layer.transform.y), (12.0, -8.0));
        let PreviewContent::Script { plan } = &layer.content else {
            panic!("script layer content, found {:?}", layer.content);
        };
        assert_eq!(plan.script_name, "dot");
        assert_eq!((plan.frame, plan.totalframe), (5, 30));
        assert_eq!(plan.tracks, [("track0".to_owned(), 4.0)]);
        assert_eq!(plan.checks, [("check0".to_owned(), true)]);
        // The plan is evaluatable from what the planner handed over.
        let output = plan
            .evaluate(&freya_nle_core::exo::ScriptDrawBudget::default())
            .expect("script evaluates");
        assert_eq!(output.draws.len(), 1);
    }

    #[test]
    fn script_cache_is_invalidated_by_edits_on_a_referenced_layer() {
        let mut doc = document(json!({
            "version":3,"settings":{"width":640,"height":360,"fps":30,"sampleRate":48000},
            "scenes":[{"id":1,"duration":60}],
            "clips":[{"id":1,"sceneId":1,"type":"aviutl_script","duration":30,"layer":0,
                "effects":[{"id":"aviutl_script","params":{"scriptBody":"obj.oy=getvalue('layer2.x')"}}]},
                {"id":2,"sceneId":1,"type":"rect","duration":30,"layer":1,"effects":[{"id":"transform","params":{"x":4}},{"id":"rect"}]}]
        }));
        let mut planner = PreviewPlanner::new(&doc, None);
        let mut keys = Vec::new();
        for x in [4, 4, 9] {
            doc.clips
                .iter_mut()
                .find(|c| c.id == 2)
                .unwrap()
                .effects
                .iter_mut()
                .find(|e| e.id == "transform")
                .unwrap()
                .params
                .insert("x".into(), json!(x));
            planner.rebuild(&doc, None);
            let planned = planner.build(&doc, 1, 0).unwrap();
            let source = planned
                .scene
                .layers
                .iter()
                .find(|l| l.clip_id == 1)
                .unwrap();
            keys.push(source.render_cache_key());
            let PreviewContent::Script { plan } = &source.content else {
                panic!()
            };
            assert_eq!(
                plan.evaluate(&Default::default()).unwrap().transform.oy,
                f64::from(x)
            );
        }
        assert_eq!(keys[0], keys[1]);
        assert_ne!(keys[1], keys[2]);
    }

    #[test]
    fn getinfo_saving_tracks_the_planner_mode_for_both_script_kinds() {
        let document = document(json!({
            "version":3,"settings":{"width":640,"height":360,"fps":30,"sampleRate":48000},
            "scenes":[{"id":1,"duration":60}],
            "clips":[{"id":1,"sceneId":1,"type":"aviutl_script","duration":30,"layer":0,
                "effects":[{"id":"aviutl_script","params":{"scriptBody":"obj.oy=getinfo('saving') and 15 or 3"}},
                    {"id":"aviutl_anm_script","params":{"scriptBody":"obj.ox=obj.getinfo('saving') and 10 or 2"}}]}]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        for (saving, rebuild) in [(false, false), (true, false), (true, true), (false, false)] {
            planner.set_exporting(saving);
            if rebuild {
                planner.rebuild(&document, None);
            }
            let frame = planner.build(&document, 1, 0).unwrap();
            let layer = &frame.scene.layers[0];
            assert_eq!(layer.transform.x, if saving { 10.0 } else { 2.0 });
            let PreviewContent::Script { plan } = &layer.content else {
                panic!()
            };
            assert_eq!(
                plan.evaluate(&Default::default()).unwrap().transform.oy,
                if saving { 15.0 } else { 3.0 }
            );
        }
    }

    #[test]
    fn animation_inversion_accepts_the_five_classic_flags() {
        let document = document(json!({
            "version":3, "settings":{"width":640,"height":360,"fps":30,"sampleRate":48000},
            "scenes":[{"id":1,"duration":60}],
            "clips":[{"id":1,"sceneId":1,"type":"rect","duration":30,"layer":0,
                "effects":[{"id":"rect"},
                    {"id":"aviutl_anm_script","params":{"scriptBody":"effect('反转','上下翻转',obj.frame%2,'左右翻转','1','亮度反转',1,'色相反转',0,'透明度反转',true)"}}
                ]}]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        for frame in [0, 1] {
            let plan = planner.build(&document, 1, frame).unwrap();
            assert_eq!(
                plan.scene.layers[0].effects,
                [VisualEffect::ExEditInvert {
                    flip_x: true,
                    flip_y: frame == 1,
                    luma: true,
                    chroma: false,
                    alpha: true,
                }]
            );
        }
    }

    #[test]
    fn diagonal_clip_uses_the_shapes_own_unscaled_dimensions() {
        let document = document(json!({
            "version":3, "settings":{"width":640,"height":360,"fps":30,"sampleRate":48000},
            "scenes":[{"id":1,"duration":60}],
            "clips":[{"id":1,"sceneId":1,"type":"rect","duration":30,"layer":0,
                "effects":[
                    {"id":"rect","params":{"sizeW":80,"sizeH":40}},
                    {"id":"transform","params":{"scale":150}},
                    {"id":"aviutl_anm_script","params":{"scriptBody":"effect('斜向裁剪','中心X',obj.w/2-3,'中心Y',-obj.h/2,'角度',270,'宽',-5,'模糊',6)"}}
                ]}]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        let plan = planner.build(&document, 1, 0).unwrap();
        assert_eq!(
            plan.scene.layers[0].effects,
            [VisualEffect::ExEditDiagonalClip {
                center: [37.0, -20.0],
                angle: 270.0,
                width: -5.0,
                blur: 6.0,
            }]
        );
    }

    #[test]
    fn animation_filters_keep_stack_order_and_follow_the_frame() {
        let document = document(json!({
            "version":3, "settings":{"width":640,"height":360,"fps":30,"sampleRate":48000},
            "scenes":[{"id":1,"duration":60}],
            "clips":[{"id":1,"sceneId":1,"type":"text","duration":30,"layer":0,
                "effects":[
                    {"id":"text","params":{"text":"M"}},
                    {"id":"mosaic","params":{"size":3}},
                    {"id":"aviutl_anm_script","params":{"scriptBody":"obj.ox=7; obj.effect('单色化','color',0x00ff00,'strength',25,'亮度保持',false); effect('模糊','size',obj.frame+1)"}},
                    {"id":"blur","params":{"size":8}},
                    {"id":"aviutl_anm_script","params":{"scriptBody":"obj.effect('モザイク','タイル風',1)"}}
                ]}]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        for frame in [0, 15, 0] {
            let plan = planner.build(&document, 1, frame).unwrap();
            assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
            let layer = &plan.scene.layers[0];
            assert_eq!(layer.transform.x, 7.0);
            assert_eq!(
                layer.effects,
                [
                    VisualEffect::Mosaic { size: 3.0 },
                    VisualEffect::Monochrome {
                        color: [0.0, 1.0, 0.0],
                        strength: 0.25,
                        preserve_luma: false
                    },
                    VisualEffect::ExEditBlur {
                        radii: [(frame + 1) as u32; 2],
                        glow: 0,
                        fixed: false
                    },
                    VisualEffect::Blur {
                        size: 8.0,
                        quality: 1.0
                    },
                    VisualEffect::ExEditMosaic {
                        size: 12,
                        tile: true
                    },
                ]
            );
        }
    }

    #[test]
    fn failed_animation_drops_its_filters_and_transform_but_not_its_neighbors() {
        for tail in [
            "error('broken')",
            "obj.effect('unknown')",
            "obj.draw()",
            "obj.ox=0/0",
            "obj.effect('模糊','aspect',0/0)",
            "for i=1,1025 do effect() end",
        ] {
            let body = format!("obj.ox=55; obj.effect('单色化'); {tail}");
            let document = document(json!({
                "version":3,"settings":{"width":640,"height":360,"fps":30,"sampleRate":48000},
                "scenes":[{"id":1,"duration":60}],
                "clips":[{"id":1,"sceneId":1,"type":"text","duration":30,"layer":0,
                    "effects":[{"id":"text","params":{"text":"M"}},
                        {"id":"aviutl_anm_script","params":{"scriptBody":"obj.ox=4"}},
                        {"id":"aviutl_anm_script","params":{"scriptBody":body}},
                        {"id":"aviutl_anm_script","params":{"scriptBody":"obj.ox=2; effect('模糊','size',4)"}}]}]
            }));
            let mut planner = PreviewPlanner::new(&document, None);
            let plan = planner.build(&document, 1, 0).unwrap();
            let layer = &plan.scene.layers[0];
            assert_eq!(layer.transform.x, 6.0, "{tail}");
            assert_eq!(
                layer.effects,
                [VisualEffect::ExEditBlur {
                    radii: [4; 2],
                    glow: 0,
                    fixed: false
                }],
                "{tail}"
            );
        }
    }

    #[test]
    fn only_visible_animations_spend_the_shared_frame_budget() {
        let clip = |id, layer, body: &str| {
            json!({
                "id":id, "sceneId":1, "type":"text", "duration":30, "layer":layer,
                "effects":[{"id":"text","params":{"text":"M"}},
                    {"id":"aviutl_anm_script","params":{"scriptBody":body}}]
            })
        };
        let mut document = document(json!({
            "version":3, "settings":{"width":640,"height":360,"fps":30,"sampleRate":48000},
            "scenes":[{"id":1,"duration":60}],
            "clips":[clip(1,0,"while true do end"),clip(2,1,"obj.ox=27")]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        let both = planner.build(&document, 1, 0).unwrap();
        assert_eq!(both.scene.layers[1].transform.x, 0.0);
        document.scenes[0].hidden_layers.push(0);
        let visible = planner.build(&document, 1, 0).unwrap();
        assert_eq!(visible.scene.layers.len(), 1);
        assert_eq!(visible.scene.layers[0].transform.x, 27.0);
    }

    #[test]
    fn a_refused_animation_is_reported_as_omitted_work() {
        // The animation sits after a native effect, so replaying it would need
        // that effect's pixels; the planner refuses it, and the plan records
        // the omission so an export cannot present the result as complete.
        let document = document(json!({
            "version": 3,
            "settings": {"width": 320, "height": 180, "fps": 30, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 60}],
            "clips": [{
                "id": 1, "sceneId": 1, "type": "text", "start": 0, "duration": 60, "layer": 0,
                "effects": [
                    {"id": "text", "params": {"text": "M"}},
                    {"id": "blur", "params": {"size": 8}},
                    {"id": "aviutl_anm_script", "params": {"scriptBody":
                        "obj.load('figure','円',0xffffff,10); obj.draw(); obj.ox=5"}}
                ]
            }]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        let planned = planner.build(&document, 1, 0).unwrap();
        assert_eq!(
            planned.omitted_animation,
            ["clip #1 animation needs pixels after GPU effect blur"]
        );
    }

    #[test]
    fn an_animation_script_folds_its_mutation_into_the_layer_transform() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 640, "height": 360, "fps": 30.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 60}],
            "clips": [{
                "id": 1,
                "sceneId": 1,
                "type": "text",
                "start": 0,
                "duration": 30,
                "layer": 0,
                "effects": [
                    {"id": "text", "params": {"text": "MM"}},
                    {"id": "aviutl_anm_script", "params": {
                        "scriptBody": "obj.ox = obj.track0; obj.alpha = 0.5",
                        "exoTracks": {"track0": "24"}
                    }},
                    {"id": "transform", "params": {"x": 10, "scale": 200, "opacity": 0.8}}
                ]
            }]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        let planned = planner.build(&document, 1, 0).expect("scene plans");
        assert!(planned.warnings.is_empty(), "{:?}", planned.warnings);
        let transform = planned.scene.layers[0].transform;
        // Offsets add and alpha multiplies, on top of the object's own placement.
        assert_eq!(transform.x, 34.0);
        assert!((transform.scale_percent - 200.0).abs() < 1e-6);
        assert!((transform.opacity - 0.4).abs() < 1e-6);
    }

    #[test]
    fn a_planned_animation_text_load_measures_before_positioning() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 640, "height": 360, "fps": 30.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 60}],
            "clips": [{
                "id": 1,
                "sceneId": 1,
                "type": "rect",
                "start": 0,
                "duration": 30,
                "layer": 0,
                "effects": [
                    {"id": "rect", "params": {"sizeW": 20, "sizeH": 20}},
                    {"id": "aviutl_anm_script", "params": {
                        "scriptBody": "local ok=obj.load('text', 'MM'); assert(ok); assert(obj.w>0, 'w='..obj.w); obj.ox=obj.w; obj.oy=obj.h"
                    }}
                ]
            }]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        let planned = planner.build(&document, 1, 0).expect("scene plans");
        assert!(planned.warnings.is_empty(), "{:?}", planned.warnings);
        // The loaded text becomes an implicit draw, so its position is applied by
        // the CPU animation pass. Its presence proves the script's asserts saw
        // measured dimensions during planning.
        assert!(planned.scene.layers[0].animation.is_some());
    }

    #[test]
    fn every_transform_field_reaches_the_compositor_with_its_own_default() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 10.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 300}],
            "clips": [{
                "id": 1,
                "sceneId": 1,
                "type": "text",
                "start": 0,
                "duration": 120,
                "layer": 0,
                "effects": [{"id": "text", "params": {"text": "hello"}}]
            }]
        }));
        let mut planner = PreviewPlanner::new(&document, None);
        let planned = planner.build(&document, 1, 0).expect("scene plans");
        let reached = planned.scene.layers[0].transform;
        let reference = LayerTransform::default();

        assert_eq!(reached.x, reference.x, "x");
        assert_eq!(reached.y, reference.y, "y");
        assert_eq!(reached.z, reference.z, "z");
        assert_eq!(
            reached.scale_percent, reference.scale_percent,
            "scale_percent"
        );
        assert_eq!(reached.aspect, reference.aspect, "aspect");
        assert_eq!(
            reached.rotation_x_degrees, reference.rotation_x_degrees,
            "rotation_x"
        );
        assert_eq!(
            reached.rotation_y_degrees, reference.rotation_y_degrees,
            "rotation_y"
        );
        assert_eq!(
            reached.rotation_z_degrees, reference.rotation_z_degrees,
            "rotation_z"
        );
        assert_eq!(reached.pivot_x, reference.pivot_x, "pivot_x");
        assert_eq!(reached.pivot_y, reference.pivot_y, "pivot_y");
        assert_eq!(reached.pivot_z, reference.pivot_z, "pivot_z");
        assert_eq!(reached.opacity, reference.opacity, "opacity");
        assert_eq!(
            reached.backface_visible, reference.backface_visible,
            "backface_visible"
        );
    }

    /// A plain object must not be stretched.
    ///
    /// `aspect` reaches the compositor, which multiplies by `1.0 + aspect`.
    /// An object with no standard drawing, or one that omits the parameter,
    /// therefore has to arrive as 0. It used to arrive as 100 (the panel's
    /// percentage convention), which multiplied the quad by 101 in X — the
    /// whole picture pushed off screen.
    #[test]
    fn an_object_without_a_standard_drawing_is_not_stretched() {
        for effects in [
            json!([{"id": "text", "params": {"text": "hello"}}]),
            json!([
                {"id": "transform", "params": {"x": 10}},
                {"id": "text", "params": {"text": "hello"}}
            ]),
        ] {
            let document = document(json!({
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 10.0, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "duration": 300}],
                "clips": [{
                    "id": 1,
                    "sceneId": 1,
                    "type": "text",
                    "start": 0,
                    "duration": 120,
                    "layer": 0,
                    "effects": effects
                }]
            }));
            let mut planner = PreviewPlanner::new(&document, None);
            let planned = planner.build(&document, 1, 0).expect("scene plans");
            let transform = planned.scene.layers[0].transform;
            assert_eq!(
                transform.aspect, 0.0,
                "aspect must reach the compositor as a ratio: {}",
                transform.aspect
            );
            assert_eq!(transform.scale_percent, 100.0);
        }
    }

    #[test]
    fn media_paths_are_resolved_relative_to_the_project_file() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 60.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 300}],
            "clips": [{
                "id": 7,
                "sceneId": 1,
                "type": "image",
                "start": 0,
                "duration": 60,
                "layer": 2,
                "effects": [{"id": "image", "params": {"path": "media/still.png"}}]
            }]
        }));
        let project_path = Path::new("/tmp/freya-nle-preview/project.aviqtl");
        let mut planner = PreviewPlanner::new(&document, Some(project_path));

        let planned = planner.build(&document, 1, 0).expect("scene plans");

        let PreviewContent::Media { path, .. } = &planned.scene.layers[0].content else {
            panic!("image clip should remain a media source");
        };
        assert_eq!(path, Path::new("/tmp/freya-nle-preview/media/still.png"));
    }

    #[test]
    fn recursive_scene_references_are_skipped_with_a_warning() {
        let document = document(json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 60.0, "sampleRate": 48000},
            "scenes": [
                {"id": 1, "name": "Root", "duration": 300},
                {"id": 2, "name": "Nested", "duration": 300}
            ],
            "clips": [
                {
                    "id": 10,
                    "sceneId": 1,
                    "type": "scene",
                    "start": 0,
                    "duration": 60,
                    "layer": 1,
                    "effects": [{"id": "scene", "params": {"targetSceneId": 2}}]
                },
                {
                    "id": 11,
                    "sceneId": 2,
                    "type": "scene",
                    "start": 0,
                    "duration": 60,
                    "layer": 1,
                    "effects": [{"id": "scene", "params": {"targetSceneId": 1}}]
                }
            ]
        }));
        let mut planner = PreviewPlanner::new(&document, None);

        let planned = planner.build(&document, 1, 0).expect("scene plans");

        assert_eq!(planned.warnings.len(), 1);
        assert!(planned.warnings[0].contains("recursively references scene #1"));
        let PreviewContent::Scene { scene } = &planned.scene.layers[0].content else {
            panic!("outer scene reference should remain visible");
        };
        assert!(scene.layers.is_empty());

        // The same planner plans every exported frame; a broken reference is
        // worth one record, not one per frame.
        let again = planner.build(&document, 1, 1).expect("scene plans");
        assert!(again.warnings.is_empty(), "{:?}", again.warnings);

        // A rebuilt planner belongs to a document again: the same ids say
        // nothing about another project's problem, so it reports once more.
        planner.rebuild_with_media_directory(&document, None);
        let rebuilt = planner.build(&document, 1, 0).expect("scene plans");
        assert_eq!(rebuilt.warnings.len(), 1, "{:?}", rebuilt.warnings);
    }
    #[test]
    fn exedit_color_shift_maps_angle_and_strength_to_channel_offsets() {
        let close = |got: [[f32; 2]; 3], want: [[f32; 2]; 3]| {
            got.iter()
                .flatten()
                .zip(want.iter().flatten())
                .all(|(a, b)| (a - b).abs() < 1e-4)
        };
        assert!(close(
            exo_color_shift_offsets(10.0, 0.0, 100.0, 0.0),
            [[0.0, 10.0], [0.0, -10.0], [0.0, 0.0]]
        ));
        assert!(close(
            exo_color_shift_offsets(10.0, 90.0, 100.0, 1.0),
            [[-10.0, 0.0], [0.0, 0.0], [10.0, 0.0]]
        ));
        assert!(close(
            exo_color_shift_offsets(10.0, 0.0, 50.0, 5.0),
            [[0.0, 0.0], [0.0, 5.0], [0.0, -5.0]]
        ));
    }
}
