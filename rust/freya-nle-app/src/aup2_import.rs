//! Opening an AviUtl2 project (`.aup2`) as a Freya NLE project.
//!
//! The reader in `freya_nle_core::exo::aup2` turns the text document into sections and keeps
//! every value; this module decides what those values mean. AviUtl2's item names and units
//! are not ExEdit's, so the mapping is separate from the object-file importer rather than a
//! reuse of it.
//!
//! Translated today: the input objects (text, figure, image, video, audio), the standard
//! drawing effect (position, centre, scale, rotation, opacity, blend mode), and the playback
//! effect that carries volume and pan. Everything else — filters, third-party effect objects,
//! and animation beyond a value's start — stays a disabled placeholder with its name and raw
//! items, the same contract the object-file importer uses.

use crate::effect_catalog::EffectCatalog;
use crate::exo_import::PLACEHOLDER_ID;
use crate::script_catalog::ScriptCatalog;
use freya_nle_core::api::{
    ClipDocument, EffectDocument, ProjectDocument, ProjectSettings, SceneDocument,
};
use freya_nle_core::exo::{
    Aup2Effect, Aup2Object, Aup2Project, Aup2Scene, ScriptEntry, is_color,
    parse_aup2_number as parse_number,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;

/// The largest project file this module reads.
pub const MAX_PROJECT_FILE_BYTES: u64 = freya_nle_core::exo::MAX_AUP2_BYTES as u64;

/// Reads an `.aup2` file from disk.
pub fn load_project(path: &Path) -> Result<Aup2Project, String> {
    let bytes = crate::file_io::read_bounded(path, MAX_PROJECT_FILE_BYTES)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    freya_nle_core::exo::parse_aup2(&bytes).map_err(|error| format!("{}: {error}", path.display()))
}

/// A project assembled from an `.aup2` file.
pub struct PlannedProject {
    pub document: ProjectDocument,
    /// Scene the editor was showing, as a document scene id.
    pub selected_scene: i32,
    /// What could not be translated, in file order.
    pub notes: Vec<String>,
}

/// Builds a project from what the reader found.
pub fn plan_project(
    project: &Aup2Project,
    catalog: &EffectCatalog,
    scripts: Option<&ScriptCatalog>,
    defaults: crate::project_io::ProjectDefaults,
) -> Result<PlannedProject, String> {
    let Some(first) = project.scenes.first() else {
        return Err("the AviUtl2 project has no scenes".to_owned());
    };
    let mut scenes = project
        .scenes
        .iter()
        .enumerate()
        .map(|(index, scene)| scene_document(scene, index as i32 + 1, defaults))
        .collect::<Vec<_>>();
    // AviUtl2's object sections carry no scene number. The reference implementation puts
    // every object in the first scene as well, so this import does the same instead of
    // inventing an association the file never recorded.
    let target = scenes[0].id;
    let fps = first.fps().clamp(1.0, 240.0);
    // Each resolved animation entry stores its body on the effect. Share one budget so a
    // project cannot multiply a large script across thousands of objects before install.
    const MAX_SCRIPT_COPY_BYTES: usize = 64 * 1024 * 1024;
    if let Some(scripts) = scripts {
        let mut total = 0usize;
        for object in &project.objects {
            let input = object.effects.first();
            let input_is_control = input.is_some_and(|effect| {
                matches!(effect.name.as_str(), "グループ制御" | "カメラ制御")
            });
            // Controls dispatch before animation lookup, so a same-named installed entry is
            // never copied for them.
            let input_animation = !input_is_control
                && input
                    .is_some_and(|effect| scripts.animation_entry_by_name(&effect.name).is_some());
            // Group/camera controls and filter objects convert their remaining stack
            // without a script catalog, so those entries become placeholders and no body
            // is copied. A non-control input animation takes the animation branch first.
            let converts_stack_without_scripts = !input_animation
                && input.is_some_and(|effect| {
                    matches!(effect.name.as_str(), "グループ制御" | "カメラ制御")
                        || effect.name == "フィルタオブジェクト"
                        || mapped_filter(effect, catalog, object.duration(), fps).is_some()
                });
            for (index, effect) in object.effects.iter().enumerate() {
                if index == 0 {
                    if input_animation
                        && let Some((_, body, _)) = scripts.animation_entry_by_name(&effect.name)
                    {
                        total = total.saturating_add(body.len());
                    }
                } else {
                    if converts_stack_without_scripts {
                        continue;
                    }
                    // A non-input effect that maps to a native filter never reaches the
                    // script branch: object_clip maps filters first.
                    if mapped_filter(effect, catalog, object.duration(), fps).is_some()
                        || matches!(effect.name.as_str(), "標準描画" | "映像再生" | "音声再生")
                    {
                        continue;
                    }
                    if let Some((_, body, _)) = scripts.animation_entry_by_name(&effect.name) {
                        total = total.saturating_add(body.len());
                    }
                }
                if total > MAX_SCRIPT_COPY_BYTES {
                    return Err(
                        "the AviUtl2 project copies more animation script text than the import allows"
                            .to_owned(),
                    );
                }
            }
        }
    }
    let mut notes = Vec::new();
    let mut clips = Vec::new();
    for object in &project.objects {
        match object_clip(
            object,
            target,
            clips.len() as i32 + 1,
            catalog,
            scripts,
            fps,
            &mut notes,
        ) {
            Some(clip) => clips.push(clip),
            None => notes.push(format!(
                "object {} at frame {} has nothing importable",
                object.id, object.start
            )),
        }
    }
    // The first scene must be long enough for the objects that landed on it.
    let last_frame = clips
        .iter()
        .map(|clip| clip.start.saturating_add(clip.duration))
        .max()
        .unwrap_or(1)
        .max(1);
    scenes[0].duration = scenes[0].duration.max(last_frame);
    let document = ProjectDocument {
        version: 3,
        settings: ProjectSettings {
            width: first.width.max(1),
            height: first.height.max(1),
            fps: first.fps().clamp(1.0, 240.0),
            sample_rate: first.audio_rate.clamp(8_000, 192_000),
            extra: Default::default(),
        },
        scenes,
        clips,
        extra: Default::default(),
    };
    let selected_scene = project
        .scenes
        .iter()
        .position(|scene| scene.index == project.display_scene)
        .map_or(1, |position| position as i32 + 1);
    Ok(PlannedProject {
        document,
        selected_scene,
        notes,
    })
}

fn scene_document(
    scene: &Aup2Scene,
    id: i32,
    defaults: crate::project_io::ProjectDefaults,
) -> SceneDocument {
    let fps = scene.fps().clamp(1.0, 240.0);
    // AviUtl2 keeps its tempo grid per scene and its offset is a frame count; Freya NLE
    // stores the offset in seconds.
    let (grid_mode, grid_bpm, grid_subdivision) = if scene.bpm > 0.0 {
        (
            "BPM".to_owned(),
            scene.bpm.clamp(1.0, 1_000.0),
            scene.beat.clamp(1, 128),
        )
    } else {
        ("Auto".to_owned(), 120.0, 4)
    };
    SceneDocument {
        id,
        name: if scene.name.is_empty() {
            format!("Scene {id}")
        } else {
            scene.name.clone()
        },
        label: String::new(),
        width: scene.width.max(1),
        height: scene.height.max(1),
        fps,
        start: 0,
        duration: 1,
        nested_duration: 0,
        locked_layers: Vec::new(),
        hidden_layers: Vec::new(),
        grid_mode,
        grid_bpm,
        grid_offset: (scene.tempo_offset / fps).max(0.0),
        grid_interval: 10,
        grid_subdivision,
        enable_snap: defaults.enable_snap,
        magnetic_snap_range: defaults.magnetic_snap_range,
        marks: Vec::new(),
        layer_settings: Vec::new(),
        extra: Default::default(),
    }
}

/// One imported object, before it becomes a clip.
struct ObjectImport {
    clip_type: String,
    effect: EffectDocument,
}

fn object_clip(
    object: &Aup2Object,
    scene_id: i32,
    clip_id: i32,
    catalog: &EffectCatalog,
    scripts: Option<&ScriptCatalog>,
    fps: f64,
    notes: &mut Vec<String>,
) -> Option<ClipDocument> {
    let input = object.input_effect()?;
    // A filter object that controls other layers is a control object here too. AviUtl2's
    // グループ制御 affects the layers below it (`対象レイヤー数` of them), and this project's
    // GroupControl affects the same following layer range, so the item names map directly.
    if input.name == "グループ制御" {
        return group_control_clip(object, input, scene_id, clip_id, catalog, fps, notes);
    }
    if input.name == "カメラ制御" {
        return camera_control_clip(object, input, scene_id, clip_id, catalog, fps, notes);
    }
    // An AviUtl2 animation entry used as a filter object animates the composition below;
    // the classic sandbox runs it when the entry stays inside the API both formats share.
    if let Some(scripts) = scripts
        && let Some((entry, body, directory)) = scripts.animation_entry_by_name(&input.name)
    {
        let mut script = script_effect(entry, body, directory, input, scripts);
        script.enabled = !input.disabled;
        let metadata = catalog.find("frame_buffer")?;
        let buffer = effect_from(metadata);
        let mut effects = vec![buffer, script];
        append_remaining_effects(object, 1, &mut effects, catalog, Some(scripts), fps, notes);
        return Some(ClipDocument {
            id: clip_id,
            scene_id,
            clip_type: "frame_buffer".to_owned(),
            start: object.start,
            duration: object.duration().max(1),
            layer: object.layer,
            clip_by_upper_object: false,
            group: None,
            params: Map::new(),
            audio_plugins: Vec::new(),
            effects,
            extra: BTreeMap::new(),
        });
    }
    // A filter object processes the composition below it. `フィルタオブジェクト` is the
    // wrapper AviUtl2 writes when an object is nothing but filters; otherwise the first
    // effect itself is the filter. Promote it to a frame-buffer clip, which captures the
    // lower layers and then applies the filters, matching the filter object's role.
    let filter_start = if input.name == "フィルタオブジェクト" {
        Some(1)
    } else if mapped_filter(input, catalog, object.duration(), fps).is_some() {
        Some(0)
    } else {
        None
    };
    if let Some(start) = filter_start {
        return filter_object_clip(object, start, scene_id, clip_id, catalog, fps, notes);
    }
    let imported = match input.name.as_str() {
        "テキスト" => text_object(input, catalog, object.duration(), notes),
        "図形" => figure_object(input, catalog, object.duration(), notes),
        "画像ファイル" => media_object(input, "image", "path", catalog),
        "動画ファイル" | "映像再生" => video_object(input, catalog),
        "音声ファイル" => audio_object(input, catalog),
        other => {
            notes.push(format!(
                "object {}: {other} is not an importable AviUtl2 object, kept as a placeholder",
                object.id
            ));
            Some(ObjectImport {
                clip_type: format!("aup2.{other}"),
                effect: placeholder(input, &format!("{other}: no Freya NLE object")),
            })
        }
    }?;
    if input.name == "映像再生" {
        notes.push(format!(
            "object {}: 映像再生 is imported as a video object; its audio stream is not imported",
            object.id
        ));
    }
    let mut effects = Vec::new();
    if let Some(transform) = transform_effect(object, catalog) {
        effects.push(transform);
    }
    let mut object_effect = imported.effect;
    // The playback effect adjusts the audio object rather than adding a filter.
    if let Some(playback) = object.effect("音声再生") {
        apply_playback(&mut object_effect, playback, object.duration());
    }
    let mut placeholders = Vec::new();
    for effect in &object.effects {
        if std::ptr::eq(effect, input)
            || matches!(effect.name.as_str(), "標準描画" | "映像再生" | "音声再生")
        {
            continue;
        }
        if let Some(mapped) = mapped_filter(effect, catalog, object.duration(), fps) {
            placeholders.push(mapped);
            continue;
        }
        if let Some(scripts) = scripts
            && let Some((entry, body, directory)) = scripts.animation_entry_by_name(&effect.name)
        {
            let mut script = script_effect(entry, body, directory, effect, scripts);
            script.enabled = !effect.disabled;
            placeholders.push(script);
            continue;
        }
        notes.push(format!(
            "object {}: {} has no Freya NLE filter mapping, kept as a placeholder",
            object.id, effect.name
        ));
        placeholders.push(placeholder(
            effect,
            &format!("{}: no Freya NLE effect mapping", effect.name),
        ));
    }
    effects.extend(placeholders);
    if input.name == "映像再生"
        && let Some(metadata) = catalog.find("audio")
    {
        // The video object's path is played by the audio planner as well. A muted audio
        // effect keeps playback silent until the audio stream is actually imported.
        let mut mute = effect_from(metadata);
        mute.params.insert("mute".to_owned(), Value::Bool(true));
        effects.push(mute);
    }
    effects.push(object_effect);
    let mut extra = BTreeMap::new();
    if !object.sections.is_empty() {
        // Section boundaries are kept but the clip is imported as one span; per-section
        // values are not modelled yet.
        extra.insert(
            "aup2.frameSections".to_owned(),
            Value::Array(
                object
                    .sections
                    .iter()
                    .map(|&frame| Value::from(frame))
                    .collect(),
            ),
        );
    }
    for (key, value) in &object.entries {
        // `layer` and `frame` are already fields. Everything else — camera, clipping,
        // clipping.upper, group.control, focus, label — is AviUtl2 object routing the clip
        // has no field for; keeping it verbatim beats guessing which flag maps where.
        if matches!(key.as_str(), "layer" | "frame") {
            continue;
        }
        extra.insert(format!("aup2.{key}"), Value::from(value.clone()));
    }
    // `clipping.upper` is AviUtl2's 上のオブジェクトでクリッピング: the object is cut out by
    // the media object on the layer above. `clipping`, the clipping-object flag that makes
    // this object mask the ones below, has no counterpart here and stays in the extras.
    Some(ClipDocument {
        id: clip_id,
        scene_id,
        clip_type: imported.clip_type,
        start: object.start,
        duration: object.duration().max(1),
        layer: object.layer,
        clip_by_upper_object: object.flag("clipping.upper"),
        group: None,
        params: Map::new(),
        audio_plugins: Vec::new(),
        effects,
        extra,
    })
}

/// The catalogue entry's default parameter map, turned into an effect.
fn effect_from(metadata: &freya_nle_core::api::EffectMetadata) -> EffectDocument {
    EffectDocument {
        id: metadata.id.clone(),
        name: metadata.name.clone(),
        enabled: true,
        params: metadata.params.clone(),
        keyframes: None,
        extra: BTreeMap::new(),
    }
}

/// One animated item's first and last value, with the interpolation the motion maps to.
struct Motion {
    start: f64,
    end: f64,
    interpolation: &'static str,
}

/// Reads `start,end,motion,parameter`. A motion whose easing this build cannot reproduce
/// (a bezier `曲線移動`, a repeated or random motion) returns `None`, so the value imports at
/// its first frame and keeps its raw form instead of animating with invented easing.
fn motion(effect: &Aup2Effect, key: &str) -> Option<Motion> {
    let raw = effect.value(key)?;
    let fields: Vec<&str> = raw.split(',').map(str::trim).collect();
    let start = parse_number(fields.first()?)?;
    // Some items carry an extra value between the range and the motion name
    // (`110.000,100.000,100.000,直線移動,0`), so the motion token is found rather than
    // assumed to sit at a fixed position.
    let motion = fields.get(2..)?.iter().find(|field| {
        matches!(
            **field,
            "直線移動"
                | "直線移動(時間制御)"
                | "補間移動"
                | "補間移動(時間制御)"
                | "加減速移動"
                | "瞬間移動"
                | "曲線移動"
                | "反復移動"
                | "ランダム移動"
                | "回転"
                | "再生範囲"
                | "移動量指定"
        )
    })?;
    // With section values in play the last number before the motion token is the end value;
    // the numbers in between are per-section values this importer does not model.
    let end = parse_number(fields.get(fields.iter().position(|field| field == motion)? - 1)?)?;
    let interpolation = match *motion {
        "直線移動" => "linear",
        "補間移動" => "ease_in_out_cubic",
        "加減速移動" => "ease_in_out_quad",
        "瞬間移動" => "none",
        _ => return None,
    };
    Some(Motion {
        start,
        end,
        interpolation,
    })
}

/// Stores an item's value and, when it animates, its two keyframes.
///
/// AviUtl2 keeps one start and one end value per item, so a segment keyframe pair is the
/// whole animation. `convert` maps AviUtl2's units onto this project's.
fn set_numeric(
    document: &mut EffectDocument,
    source: &Aup2Effect,
    key: &str,
    param: &str,
    duration: i32,
    convert: impl Fn(f64) -> f64,
) {
    if let Some(motion) = motion(source, key) {
        let start = convert(motion.start);
        let end = convert(motion.end);
        document.params.insert(param.to_owned(), Value::from(start));
        if duration > 1 && (start - end).abs() > f64::EPSILON {
            let keyframes = document.keyframes.get_or_insert_with(Map::new);
            keyframes.insert(
                param.to_owned(),
                json!({
                    "start": {"frame": 0, "value": start, "interp": motion.interpolation},
                    "points": [{
                        "frame": duration - 1,
                        "value": end,
                        "interp": motion.interpolation
                    }]
                }),
            );
        }
    } else if let Some(value) = static_number(source, key) {
        document
            .params
            .insert(param.to_owned(), Value::from(convert(value)));
    }
}

/// Promotes a filter object to a frame-buffer clip: the buffer captures the composition
/// below and the object's filters run over it.
fn filter_object_clip(
    object: &Aup2Object,
    start: usize,
    scene_id: i32,
    clip_id: i32,
    catalog: &EffectCatalog,
    fps: f64,
    notes: &mut Vec<String>,
) -> Option<ClipDocument> {
    let metadata = catalog.find("frame_buffer")?;
    let mut buffer = effect_from(metadata);
    // A filter effect object filters the composition under it; the unfiltered
    // lower layers must not be drawn again beside the result.
    buffer
        .params
        .insert("replaceBelow".to_owned(), Value::Bool(true));
    let duration = object.duration();
    let mut effects = vec![buffer];
    for effect in object.effects.iter().skip(start) {
        if let Some(mapped) = mapped_filter(effect, catalog, duration, fps) {
            effects.push(mapped);
        } else {
            notes.push(format!(
                "object {}: filter {} has no Freya NLE mapping, kept as a placeholder",
                object.id, effect.name
            ));
            effects.push(placeholder(
                effect,
                &format!("{}: no Freya NLE filter mapping", effect.name),
            ));
        }
    }
    if effects.len() == 1 {
        notes.push(format!(
            "object {}: the filter object has no filters",
            object.id
        ));
    }
    Some(ClipDocument {
        id: clip_id,
        scene_id,
        clip_type: "frame_buffer".to_owned(),
        start: object.start,
        duration: duration.max(1),
        layer: object.layer,
        clip_by_upper_object: false,
        group: None,
        params: Map::new(),
        audio_plugins: Vec::new(),
        effects,
        extra: BTreeMap::new(),
    })
}

/// Translates AviUtl2's グループ制御 filter object into a GroupControl clip.
fn group_control_clip(
    object: &Aup2Object,
    effect: &Aup2Effect,
    scene_id: i32,
    clip_id: i32,
    catalog: &EffectCatalog,
    fps: f64,
    notes: &mut Vec<String>,
) -> Option<ClipDocument> {
    let metadata = catalog.find("GroupControl")?;
    let mut document = effect_from(metadata);
    let duration = object.duration();
    for (item, param) in [
        ("X", "x"),
        ("Y", "y"),
        ("Z", "z"),
        ("X軸回転", "rotationX"),
        ("Y軸回転", "rotationY"),
        ("Z軸回転", "rotationZ"),
        ("拡大率", "scale"),
    ] {
        set_numeric(&mut document, effect, item, param, duration, |value| value);
    }
    if let Some(count) = static_number(effect, "対象レイヤー数") {
        document
            .params
            .insert("layerCount".to_owned(), Value::from(layer_count(count)));
    }
    document.enabled = !effect.disabled;
    capture_items(&mut document, effect);
    if object.effect("標準描画").is_some() {
        notes.push(format!(
            "object {}: a transform on a group control is not imported",
            object.id
        ));
    }
    let mut effects = vec![document];
    append_remaining_effects(object, 1, &mut effects, catalog, None, fps, notes);
    Some(ClipDocument {
        id: clip_id,
        scene_id,
        clip_type: "GroupControl".to_owned(),
        start: object.start,
        duration: duration.max(1),
        layer: object.layer,
        clip_by_upper_object: false,
        group: None,
        params: Map::new(),
        audio_plugins: Vec::new(),
        effects,
        extra: BTreeMap::new(),
    })
}

/// AviUtl2 uses 対象レイヤー数 0 for "every layer below"; this project's controls take a
/// finite count, so zero becomes the maximum layer count.
fn layer_count(count: f64) -> f64 {
    if count <= 0.0 { 512.0 } else { count }
}

/// Translates AviUtl2's カメラ制御 filter object into a camera_control clip.
fn camera_control_clip(
    object: &Aup2Object,
    effect: &Aup2Effect,
    scene_id: i32,
    clip_id: i32,
    catalog: &EffectCatalog,
    fps: f64,
    notes: &mut Vec<String>,
) -> Option<ClipDocument> {
    let metadata = catalog.find("camera_control")?;
    let mut document = effect_from(metadata);
    let duration = object.duration();
    for (item, param) in [
        ("X", "x"),
        ("Y", "y"),
        ("Z", "z"),
        ("目標X", "tx"),
        ("目標Y", "ty"),
        ("目標Z", "tz"),
        ("傾き", "roll"),
        ("視野角", "fov"),
    ] {
        set_numeric(&mut document, effect, item, param, duration, |value| value);
    }
    if let Some(count) = static_number(effect, "対象レイヤー数") {
        document
            .params
            .insert("layerCount".to_owned(), Value::from(layer_count(count)));
    }
    if static_number(effect, "深度ぼけ").is_some_and(|value| value != 0.0) {
        notes.push(format!(
            "object {}: 深度ぼけ has no Freya NLE counterpart on the camera and is not imported",
            object.id
        ));
    }
    document.enabled = !effect.disabled;
    capture_items(&mut document, effect);
    let mut effects = vec![document];
    append_remaining_effects(object, 1, &mut effects, catalog, None, fps, notes);
    Some(ClipDocument {
        id: clip_id,
        scene_id,
        clip_type: "camera_control".to_owned(),
        start: object.start,
        duration: duration.max(1),
        layer: object.layer,
        clip_by_upper_object: false,
        group: None,
        params: Map::new(),
        audio_plugins: Vec::new(),
        effects,
        extra: BTreeMap::new(),
    })
}

/// Keeps the rest of a control or animation object's stack: mapped filters run, scripts
/// attach, and anything else stays a disabled placeholder instead of disappearing.
fn append_remaining_effects(
    object: &Aup2Object,
    start: usize,
    effects: &mut Vec<EffectDocument>,
    catalog: &EffectCatalog,
    scripts: Option<&ScriptCatalog>,
    fps: f64,
    notes: &mut Vec<String>,
) {
    for effect in object.effects.iter().skip(start) {
        if matches!(effect.name.as_str(), "標準描画" | "映像再生" | "音声再生") {
            continue;
        }
        if let Some(mapped) = mapped_filter(effect, catalog, object.duration(), fps) {
            effects.push(mapped);
            continue;
        }
        if let Some(scripts) = scripts
            && let Some((entry, body, directory)) = scripts.animation_entry_by_name(&effect.name)
        {
            let mut script = script_effect(entry, body, directory, effect, scripts);
            script.enabled = !effect.disabled;
            effects.push(script);
            continue;
        }
        notes.push(format!(
            "object {}: {} has no Freya NLE filter mapping, kept as a placeholder",
            object.id, effect.name
        ));
        effects.push(placeholder(
            effect,
            &format!("{}: no Freya NLE effect mapping", effect.name),
        ));
    }
}

fn text_object(
    effect: &Aup2Effect,
    catalog: &EffectCatalog,
    duration: i32,
    notes: &mut Vec<String>,
) -> Option<ObjectImport> {
    let metadata = catalog.find("text")?;
    let mut effect_document = effect_from(metadata);
    effect_document.enabled = !effect.disabled;
    if let Some(text) = effect.text("テキスト") {
        effect_document
            .params
            .insert("text".to_owned(), Value::from(text));
    }
    if let Some(font) = effect.value("フォント").filter(|font| !font.is_empty()) {
        effect_document
            .params
            .insert("fontFamily".to_owned(), Value::from(font.to_owned()));
    }
    for (key, param) in [
        ("サイズ", "fontSize"),
        ("字間", "letterSpacing"),
        ("行間", "lineSpacing"),
    ] {
        set_numeric(
            &mut effect_document,
            effect,
            key,
            param,
            duration,
            |value| value,
        );
    }
    let params = &mut effect_document.params;
    if let Some(color) = effect.value("文字色").filter(|color| is_color(color)) {
        params.insert(
            "color".to_owned(),
            Value::from(format!("#{}", color.trim())),
        );
    }
    if let Some(alignment) = effect.value("文字揃え").and_then(aup2_text_alignment) {
        params.insert("alignment".to_owned(), Value::from(alignment));
    }
    if let Some(decoration) = effect.value("文字装飾") {
        let decoration = decoration.to_owned();
        let shadow = effect.value("影・縁色").filter(|color| is_color(color));
        if decoration.contains("縁") {
            params.insert("outlineEnabled".to_owned(), Value::Bool(true));
            if let Some(color) = shadow {
                params.insert(
                    "outlineColor".to_owned(),
                    Value::from(format!("#{}", color.trim())),
                );
            }
        } else if decoration.contains("影") {
            params.insert("shadowEnabled".to_owned(), Value::Bool(true));
            if let Some(color) = shadow {
                params.insert(
                    "shadowColor".to_owned(),
                    Value::from(format!("#{}", color.trim())),
                );
            }
        } else if decoration != "標準文字" {
            notes.push(format!("text decoration {decoration:?} has no counterpart"));
        }
        effect_document
            .extra
            .insert("aup2文字装飾".to_owned(), Value::from(decoration));
    }
    capture_items(&mut effect_document, effect);
    Some(ObjectImport {
        clip_type: "text".to_owned(),
        effect: effect_document,
    })
}

/// Translates the horizontal part of an AviUtl2 alignment label.
///
/// AviUtl2 stores the label itself (`左寄せ[上]`, centre, right, justify, and
/// vertical-writing variants). Freya's alignment is the Qt horizontal flag, so
/// only the horizontal choice has a counterpart; vertical writing is left at
/// the default and stays available in the original items.
fn aup2_text_alignment(value: &str) -> Option<i64> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    if value.starts_with('縦') || lower.starts_with("vertical") {
        return None;
    }
    if value.starts_with('左') || lower.starts_with("left") {
        Some(1)
    } else if value.starts_with('右') || lower.starts_with("right") {
        Some(2)
    } else if value.starts_with("中央")
        || value.starts_with("居中")
        || lower.starts_with("center")
        || lower.starts_with("centre")
    {
        Some(4)
    } else if value.starts_with("両端") || value.starts_with("均等") || lower.starts_with("justify")
    {
        Some(8)
    } else {
        None
    }
}

fn figure_object(
    effect: &Aup2Effect,
    catalog: &EffectCatalog,
    duration: i32,
    notes: &mut Vec<String>,
) -> Option<ObjectImport> {
    let kind = effect
        .value("図形の種類")
        .or_else(|| effect.value("図形"))
        .unwrap_or("四角形");
    let (object_id, sides, shape_type) = match kind {
        "背景" | "四角形" => ("rect", 4, Some("polygon")),
        "円" => ("polygon_shape", 64, None),
        "三角形" => ("polygon_shape", 3, None),
        "五角形" => ("polygon_shape", 5, None),
        "六角形" => ("polygon_shape", 6, None),
        "星型" => ("rect", 5, Some("star")),
        other => {
            notes.push(format!(
                "figure {other:?} has no Freya NLE counterpart, kept as a placeholder"
            ));
            return Some(ObjectImport {
                clip_type: format!("aup2.{other}"),
                effect: placeholder(effect, &format!("figure {other:?} is not supported")),
            });
        }
    };
    let metadata = catalog.find(object_id)?;
    let mut document = effect_from(metadata);
    document.enabled = !effect.disabled;
    // AviUtl2's サイズ is the full bounding size; a positive 縦横比 grows the height, a
    // negative one grows the width, both as percentages.
    let aspect = static_number(effect, "縦横比").unwrap_or(0.0);
    let (width_factor, height_factor) = if aspect >= 0.0 {
        (1.0, (1.0 + aspect / 100.0).max(0.0))
    } else {
        ((1.0 + aspect / 100.0).max(0.0), 1.0)
    };
    // AviUtl2's サイズ drives both extents; the aspect stretches one of them.
    set_numeric(
        &mut document,
        effect,
        "サイズ",
        "sizeW",
        duration,
        |size| size * width_factor,
    );
    set_numeric(
        &mut document,
        effect,
        "サイズ",
        "sizeH",
        duration,
        |size| size * height_factor,
    );
    document
        .params
        .insert("sides".to_owned(), Value::from(sides));
    if let Some(shape_type) = shape_type {
        document
            .params
            .insert("shapeType".to_owned(), Value::from(shape_type));
    }
    if let Some(color) = effect.value("色").filter(|color| is_color(color)) {
        document.params.insert(
            "color".to_owned(),
            Value::from(format!("#{}", color.trim())),
        );
        // A line width below the filled threshold draws an outline in the same colour;
        // AviUtl2 uses thousandths of the rendered thickness.
        let line_width = static_number(effect, "ライン幅").unwrap_or(4000.0);
        if line_width < 4000.0 {
            document.params.insert(
                "strokeColor".to_owned(),
                Value::from(format!("#{}", color.trim())),
            );
            document
                .params
                .insert("strokeWidth".to_owned(), Value::from(line_width / 100.0));
        }
    }
    capture_items(&mut document, effect);
    Some(ObjectImport {
        clip_type: object_id.to_owned(),
        effect: document,
    })
}

fn media_object(
    effect: &Aup2Effect,
    object_id: &str,
    path_param: &str,
    catalog: &EffectCatalog,
) -> Option<ObjectImport> {
    let metadata = catalog.find(object_id)?;
    let mut document = effect_from(metadata);
    document.enabled = !effect.disabled;
    if let Some(path) = effect
        .text("ファイル")
        .or_else(|| effect.text("file"))
        .filter(|path| !path.is_empty())
    {
        document
            .params
            .insert(path_param.to_owned(), Value::from(path));
    }
    capture_items(&mut document, effect);
    Some(ObjectImport {
        clip_type: object_id.to_owned(),
        effect: document,
    })
}

fn video_object(effect: &Aup2Effect, catalog: &EffectCatalog) -> Option<ObjectImport> {
    let mut import = media_object(effect, "video", "path", catalog)?;
    if let Some(position) = static_number(effect, "再生位置") {
        import
            .effect
            .params
            .insert("startFrame".to_owned(), Value::from(position.max(0.0)));
    }
    if let Some(speed) = static_number(effect, "再生速度") {
        import
            .effect
            .params
            .insert("speed".to_owned(), Value::from(speed.clamp(0.1, 1000.0)));
    }
    Some(import)
}

fn audio_object(effect: &Aup2Effect, catalog: &EffectCatalog) -> Option<ObjectImport> {
    let mut import = media_object(effect, "audio", "source", catalog)?;
    if let Some(position) = static_number(effect, "再生位置") {
        import
            .effect
            .params
            .insert("startTime".to_owned(), Value::from(position.max(0.0)));
    }
    if let Some(speed) = static_number(effect, "再生速度") {
        import
            .effect
            .params
            .insert("speed".to_owned(), Value::from(speed.clamp(1.0, 400.0)));
    }
    Some(import)
}

/// AviUtl2's 音声再生 carries the volume and pan for the audio object.
fn apply_playback(effect: &mut EffectDocument, playback: &Aup2Effect, duration: i32) {
    if !playback.disabled {
        // AviUtl2's volume is a percentage; Freya NLE stores a multiplier.
        set_numeric(effect, playback, "音量", "volume", duration, |value| {
            (value / 100.0).clamp(0.0, 2.0)
        });
        set_numeric(effect, playback, "左右", "pan", duration, |value| {
            (value / 100.0).clamp(-1.0, 1.0)
        });
    }
    // The input effect already owns `aup2Items`; playback items go in their own map so
    // unmapped input items are not replaced.
    capture_items_as(effect, playback, "aup2PlaybackItems");
}

/// One AviUtl2 filter and the catalogue effect it maps onto.
struct FilterMapping {
    /// AviUtl2's native effect name.
    name: &'static str,
    /// Catalogue effect id.
    target: &'static str,
    /// `(item, parameter, scale)`.
    numbers: &'static [(&'static str, &'static str, f64)],
    /// `(item, parameter)` for six-hex-digit colours.
    colors: &'static [(&'static str, &'static str)],
    /// `(item, parameter)` for checkboxes.
    checks: &'static [(&'static str, &'static str)],
}

/// Filters whose item meaning and unit agree with this catalogue's effect. Effects whose
/// model differs (キー合成, 発光/グロー scaling, ワイプ) are not listed and stay placeholders.
const FILTER_MAPPINGS: &[FilterMapping] = &[
    FilterMapping {
        name: "色調補正",
        target: "color_correction",
        numbers: &[
            ("明るさ", "brightness", 1.0),
            ("コントラスト", "contrast", 1.0),
            ("色相", "hue", 1.0),
            ("輝度", "lightness", 1.0),
            ("彩度", "saturation", 1.0),
        ],
        colors: &[],
        checks: &[],
    },
    FilterMapping {
        name: "単色化",
        target: "monochrome",
        numbers: &[("強さ", "strength", 1.0)],
        colors: &[("色", "color")],
        checks: &[("輝度を保持する", "preserveLuma")],
    },
    FilterMapping {
        name: "ぼかし",
        target: "blur",
        numbers: &[("範囲", "size", 1.0)],
        colors: &[],
        checks: &[],
    },
    FilterMapping {
        name: "モザイク",
        target: "mosaic",
        numbers: &[("サイズ", "size", 1.0)],
        colors: &[],
        checks: &[],
    },
    FilterMapping {
        name: "クリッピング",
        target: "clipping",
        numbers: &[
            ("上", "top", 1.0),
            ("下", "bottom", 1.0),
            ("左", "left", 1.0),
            ("右", "right", 1.0),
        ],
        colors: &[],
        checks: &[("中心の位置を変更", "center")],
    },
    FilterMapping {
        name: "縁取り",
        target: "border",
        numbers: &[("サイズ", "size", 1.0), ("ぼかし", "blur", 1.0)],
        colors: &[("縁色", "color")],
        checks: &[],
    },
    FilterMapping {
        name: "ドロップシャドウ",
        target: "drop_shadow",
        numbers: &[
            ("X", "x", 1.0),
            ("Y", "y", 1.0),
            ("拡散", "radius", 1.0),
            ("濃さ", "opacity", 1.0),
        ],
        colors: &[("影色", "color")],
        checks: &[],
    },
    FilterMapping {
        name: "斜めクリッピング",
        target: "diagonal_clipping",
        numbers: &[
            ("中心X", "centerX", 1.0),
            ("中心Y", "centerY", 1.0),
            ("角度", "angle", 1.0),
            ("幅", "width", 1.0),
            ("ぼかし", "blur", 1.0),
        ],
        colors: &[],
        checks: &[],
    },
    FilterMapping {
        name: "方向ブラー",
        target: "directional_blur",
        numbers: &[("範囲", "length", 1.0), ("角度", "angle", 1.0)],
        colors: &[],
        checks: &[],
    },
];

/// Builds an `aviutl_anm_script` effect from an AviUtl2 animation entry.
///
/// The entry's trackbar and checkbox labels are the item names the project stores, so the
/// values are re-keyed to the `trackN`/`checkN` names the script reads.
/// Values a project may contribute to the executable dialog block. Numbers, booleans and
/// the empty table cannot introduce statements; a table or quoted string could.
fn safe_script_literal(value: &str) -> bool {
    if matches!(value, "true" | "false" | "{}") {
        return true;
    }
    let digits = value.strip_prefix('-').unwrap_or(value);
    !digits.is_empty()
        && digits.bytes().any(|byte| byte.is_ascii_digit())
        && digits
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        && digits.matches('.').count() <= 1
}

fn script_effect(
    entry: &ScriptEntry,
    body: &str,
    directory: &std::path::Path,
    effect: &Aup2Effect,
    scripts: &ScriptCatalog,
) -> EffectDocument {
    let mut params = Map::new();
    params.insert("scriptBody".to_owned(), Value::from(body.to_owned()));
    params.insert(
        "scriptModuleDir".to_owned(),
        Value::from(directory.to_string_lossy().into_owned()),
    );
    if let Some(root) = scripts.module_root() {
        params.insert(
            "scriptModuleRoot".to_owned(),
            Value::from(root.to_string_lossy().into_owned()),
        );
    }
    let mut tracks = Map::new();
    for track in &entry.tracks {
        let value = effect
            .value(&track.label)
            .and_then(parse_number)
            .unwrap_or(track.default);
        params.insert(track.lua_name.clone(), Value::from(value));
        tracks.insert(track.lua_name.clone(), Value::from(value));
    }
    let mut checks = Map::new();
    for check in &entry.checks {
        let value = effect
            .value(&check.label)
            .map(|value| {
                let value = value.trim();
                value != "0" && value != "0.00"
            })
            .unwrap_or(check.default);
        params.insert(check.lua_name.clone(), Value::Bool(value));
        checks.insert(check.lua_name.clone(), Value::Bool(value));
    }
    // Named tracks/checks (`--track@vx`, `--check@mask`) are not visible to the bake
    // planner's flat trackN/checkN scan; these typed maps carry them to the sandbox.
    params.insert("exoTracks".to_owned(), Value::Object(tracks));
    params.insert("exoChecks".to_owned(), Value::Object(checks));
    // `--value@name:label,default` and `--select@name:label=default,…` are globals, not
    // trackbar fields. Pass their defaults (or the project's item when it stored one)
    // through the dialog block the sandbox executes before the body.
    let mut dialog = Vec::new();
    for marker in &entry.markers {
        if let Some(rest) = marker.strip_prefix("--value@")
            && let Some((name, tail)) = rest.split_once(':')
        {
            let (label, default) = tail.split_once(',').unwrap_or((tail, ""));
            // Project item text is untrusted: the sandbox evaluates a valid dialog block
            // as Lua. Only numbers, booleans and the empty table are accepted from the
            // project; anything else uses the installed script's default.
            let value = effect
                .value(label)
                .map(str::trim)
                .filter(|value| safe_script_literal(value))
                .unwrap_or(default.trim());
            if !value.is_empty() {
                dialog.push(format!("{}={}", name.trim(), value));
            }
        }
        if let Some(rest) = marker.strip_prefix("--select@")
            && let Some((name, tail)) = rest.split_once(':')
            && let Some((label, choices)) = tail.split_once('=')
            && let Some(default) = choices.split(',').next()
        {
            let value = effect
                .value(label)
                .map(str::trim)
                .filter(|value| safe_script_literal(value))
                .unwrap_or(default.trim());
            if !value.is_empty() {
                dialog.push(format!("{}={}", name.trim(), value));
            }
        }
    }
    if !dialog.is_empty() {
        params.insert("scriptDialog".to_owned(), Value::from(dialog.join(";")));
    }
    let raw = effect
        .entries
        .iter()
        .filter(|(key, _)| key != "effect.name")
        .map(|(key, value)| (key.clone(), Value::from(value.clone())))
        .collect::<Map<_, _>>();
    let mut extra = BTreeMap::new();
    if !raw.is_empty() {
        extra.insert("aup2Items".to_owned(), Value::Object(raw));
    }
    EffectDocument {
        id: "aviutl_anm_script".to_owned(),
        name: effect.name.clone(),
        enabled: true,
        params,
        keyframes: None,
        extra,
    }
}

/// Translates one filter when this build knows the effect and its items.
fn mapped_filter(
    effect: &Aup2Effect,
    catalog: &EffectCatalog,
    duration: i32,
    fps: f64,
) -> Option<EffectDocument> {
    // フェード stores its durations in seconds and fades fully; the catalogue stores the
    // fade amount and durations in frames.
    if effect.name == "フェード" {
        let metadata = catalog.find("fade")?;
        let mut document = effect_from(metadata);
        let frames = |seconds: f64| (seconds * fps).round().clamp(1.0, 300.0);
        let direction = |seconds: Option<f64>| match seconds {
            Some(seconds) if seconds > 0.0 => (100.0, frames(seconds)),
            _ => (0.0, 1.0),
        };
        let (fade_in, fade_in_frames) = direction(static_number(effect, "イン"));
        let (fade_out, fade_out_frames) = direction(static_number(effect, "アウト"));
        document
            .params
            .insert("fadeIn".to_owned(), Value::from(fade_in));
        document
            .params
            .insert("fadeOut".to_owned(), Value::from(fade_out));
        document
            .params
            .insert("fadeInDuration".to_owned(), Value::from(fade_in_frames));
        document
            .params
            .insert("fadeOutDuration".to_owned(), Value::from(fade_out_frames));
        document.enabled = !effect.disabled;
        capture_items(&mut document, effect);
        return Some(document);
    }
    let mapping = FILTER_MAPPINGS
        .iter()
        .find(|mapping| mapping.name == effect.name)?;
    let metadata = catalog.find(mapping.target)?;
    let mut document = effect_from(metadata);
    for (item, param, scale) in mapping.numbers {
        set_numeric(&mut document, effect, item, param, duration, |value| {
            value * scale
        });
    }
    for (item, param) in mapping.colors {
        if let Some(color) = effect.value(item).filter(|color| is_color(color)) {
            document.params.insert(
                (*param).to_owned(),
                Value::from(format!("#{}", color.trim())),
            );
        }
    }
    for (item, param) in mapping.checks {
        if let Some(value) = effect.value(item) {
            document.params.insert(
                (*param).to_owned(),
                Value::from(value != "0.00" && value != "0"),
            );
        }
    }
    document.enabled = !effect.disabled;
    capture_items(&mut document, effect);
    Some(document)
}

fn transform_effect(object: &Aup2Object, catalog: &EffectCatalog) -> Option<EffectDocument> {
    let draw = object.effect("標準描画")?;
    let metadata = catalog.find("transform")?;
    let mut effect = effect_from(metadata);
    let duration = object.duration();
    for (key, param) in [
        ("X", "x"),
        ("Y", "y"),
        ("Z", "z"),
        ("中心X", "cx"),
        ("中心Y", "cy"),
        ("中心Z", "cz"),
        ("X軸回転", "rotationX"),
        ("Y軸回転", "rotationY"),
        ("Z軸回転", "rotationZ"),
        ("拡大率", "scale"),
    ] {
        set_numeric(&mut effect, draw, key, param, duration, |value| value);
    }
    set_numeric(&mut effect, draw, "縦横比", "aspect", duration, |value| {
        (value / 100.0).clamp(-1.0, 1.0)
    });
    effect.enabled = !draw.disabled;
    // AviUtl2's 透明度 runs from 0 (opaque) to 100 (invisible); Freya NLE stores opacity.
    set_numeric(
        &mut effect,
        draw,
        "透明度",
        "opacity",
        duration,
        |value| ((100.0 - value) / 100.0).clamp(0.0, 1.0),
    );
    if let Some(mode) = draw
        .value("合成モード")
        .filter(|mode| BLEND_MODES.contains(mode))
    {
        effect
            .params
            .insert("blendMode".to_owned(), Value::from(mode.to_owned()));
    }
    capture_items(&mut effect, draw);
    Some(effect)
}

/// The blend modes the transform effect declares, so an unknown name is not passed through.
const BLEND_MODES: &[&str] = &[
    "通常",
    "スクリーン",
    "乗算",
    "オーバーレイ",
    "加算",
    "減算",
    "比較（明）",
    "比較（暗）",
    "色反転",
    "ソフトライト",
    "ハードライト",
    "差の絶対値",
    "色相",
    "彩度",
    "カラー",
    "輝度",
];

/// The start of an item's value. An animated value is `start,end,motion,parameter`; the
/// animation itself is not imported yet, so only its first frame is used.
fn static_number(effect: &Aup2Effect, key: &str) -> Option<f64> {
    effect.value(key).and_then(parse_number)
}

/// Keeps the raw items so nothing the file said is lost, including animated forms.
fn capture_items(effect: &mut EffectDocument, source: &Aup2Effect) {
    capture_items_as(effect, source, "aup2Items");
}

fn capture_items_as(effect: &mut EffectDocument, source: &Aup2Effect, key: &str) {
    let mut items = Map::new();
    for (key, value) in &source.entries {
        if key == "effect.name" {
            continue;
        }
        items.insert(key.clone(), Value::from(value.clone()));
    }
    if !items.is_empty() {
        effect.extra.insert(key.to_owned(), Value::Object(items));
    }
}

/// A disabled placeholder that keeps an effect's name and items.
fn placeholder(effect: &Aup2Effect, reason: &str) -> EffectDocument {
    let mut params = Map::new();
    params.insert(
        "exoDisplayName".to_owned(),
        Value::from(effect.name.clone()),
    );
    params.insert("aup2Reason".to_owned(), Value::from(reason.to_owned()));
    let items = effect
        .entries
        .iter()
        .filter(|(key, _)| key != "effect.name")
        .map(|(key, value)| (key.clone(), Value::from(value.clone())))
        .collect::<Map<_, _>>();
    if !items.is_empty() {
        params.insert("aup2Items".to_owned(), Value::Object(items));
    }
    EffectDocument {
        id: PLACEHOLDER_ID.to_owned(),
        name: effect.name.clone(),
        enabled: false,
        params,
        keyframes: None,
        extra: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_io::ProjectDefaults;

    const SAMPLE: &str = "[project]\nversion=2001901\ndisplay.scene=0\n\
[scene.0]\nscene=0\nname=Root\nvideo.width=1280\nvideo.height=720\nvideo.rate=60\n\
video.scale=1\naudio.rate=48000\ndisplay.tempo.bpm=120.000000\ndisplay.tempo.beat=4\n\
display.tempo.offset=0.000000\n\
[0]\nlayer=0\nframe=0,29\n\
[0.0]\neffect.name=テキスト\nテキスト=見出し\\n二行目\nフォント=Yu Gothic UI\nサイズ=64.00\n\
文字色=ff0000\n文字揃え=左寄せ[上]\n文字装飾=標準文字\n\
[0.1]\neffect.name=標準描画\nX=100.00\nY=-50.00\nZ=0.00\n中心X=0.00\n中心Y=0.00\n中心Z=0.00\n\
X軸回転=0.00\nY軸回転=0.00\nZ軸回転=15.00\n拡大率=50.00\n縦横比=0.00\n透明度=25.00\n合成モード=乗算\n\
[1]\nlayer=1\nframe=10,39\n\
[1.0]\neffect.name=図形\n図形の種類=四角形\nサイズ=200.00\n縦横比=50.00\nライン幅=4000.00\n色=00ff00\n\
[1.1]\neffect.name=標準描画\nX=0.00\n\
[2]\nlayer=2\nframe=0,59\n\
[2.0]\neffect.name=音声ファイル\nファイル=素材\\\\a.wav\n再生位置=0.00\n再生速度=100.00\n\
[2.1]\neffect.name=音声再生\n音量=80.00\n左右=-50.00\n独自=1\n\
[3]\nlayer=3\nframe=0,29\n\
[3.0]\neffect.name=点滅して登場\n周期=8.00\n";

    fn planned() -> PlannedProject {
        let project = freya_nle_core::exo::parse_aup2(SAMPLE.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan")
    }

    #[test]
    fn imports_the_scene_and_its_objects() {
        let planned = planned();
        assert_eq!(planned.document.scenes.len(), 1);
        let scene = &planned.document.scenes[0];
        assert_eq!(scene.width, 1280);
        assert_eq!(scene.fps, 60.0);
        assert_eq!(scene.grid_mode, "BPM");
        assert_eq!(scene.grid_bpm, 120.0);
        assert!(scene.duration >= 60);
        assert_eq!(planned.document.clips.len(), 4);
        assert_eq!(planned.selected_scene, 1);
    }

    #[test]
    fn text_keeps_its_body_font_colour_and_transform() {
        let planned = planned();
        let clip = &planned.document.clips[0];
        assert_eq!(clip.clip_type, "text");
        assert_eq!(clip.start, 0);
        assert_eq!(clip.duration, 30);
        let text = clip
            .effects
            .iter()
            .find(|effect| effect.id == "text")
            .expect("text effect");
        assert_eq!(text.params["text"], Value::from("見出し\n二行目"));
        assert_eq!(text.params["fontFamily"], Value::from("Yu Gothic UI"));
        assert_eq!(text.params["fontSize"], Value::from(64.0));
        assert_eq!(text.params["color"], Value::from("#ff0000"));
        assert_eq!(text.params["alignment"], Value::from(1));
        let transform = clip
            .effects
            .iter()
            .find(|effect| effect.id == "transform")
            .expect("transform");
        assert_eq!(transform.params["x"], Value::from(100.0));
        assert_eq!(transform.params["y"], Value::from(-50.0));
        assert_eq!(transform.params["rotationZ"], Value::from(15.0));
        assert_eq!(transform.params["scale"], Value::from(50.0));
        assert_eq!(transform.params["opacity"], Value::from(0.75));
        assert_eq!(transform.params["aspect"], Value::from(0.0));
        assert_eq!(transform.params["blendMode"], Value::from("乗算"));
    }

    #[test]
    fn aup2_text_alignment_keeps_its_horizontal_choice() {
        assert_eq!(aup2_text_alignment("左寄せ[上]"), Some(1));
        assert_eq!(aup2_text_alignment("中央揃え[中]"), Some(4));
        assert_eq!(aup2_text_alignment("右寄せ[下]"), Some(2));
        assert_eq!(aup2_text_alignment("両端揃え[上]"), Some(8));
        assert_eq!(aup2_text_alignment("Left [top]"), Some(1));
        assert_eq!(aup2_text_alignment("centre"), Some(4));
        // Vertical writing has no counterpart; guessing horizontal alignment
        // would lay out every column with the wrong anchor.
        assert_eq!(aup2_text_alignment("縦書き左寄せ[上]"), None);
        assert_eq!(aup2_text_alignment("Vertical center"), None);
        assert_eq!(aup2_text_alignment(""), None);
    }

    #[test]
    fn figure_uses_the_full_bounding_size_and_aspect() {
        let planned = planned();
        let clip = &planned.document.clips[1];
        assert_eq!(clip.clip_type, "rect");
        let figure = &clip.effects.last().expect("figure effect");
        assert_eq!(figure.params["sizeW"], Value::from(200.0));
        assert_eq!(figure.params["sizeH"], Value::from(300.0));
        assert_eq!(figure.params["sides"], Value::from(4));
        assert_eq!(figure.params["color"], Value::from("#00ff00"));
    }

    #[test]
    fn audio_keeps_its_path_volume_and_pan() {
        let planned = planned();
        let clip = &planned.document.clips[2];
        assert_eq!(clip.clip_type, "audio");
        let audio = clip
            .effects
            .iter()
            .find(|effect| effect.id == "audio")
            .expect("audio effect");
        assert_eq!(audio.params["source"], Value::from("素材\\a.wav"));
        assert_eq!(audio.params["volume"], Value::from(0.8));
        assert_eq!(audio.params["pan"], Value::from(-0.5));
        assert!(audio.extra["aup2Items"].get("ファイル").is_some());
        assert_eq!(audio.extra["aup2PlaybackItems"]["独自"], Value::from("1"));
    }

    #[test]
    fn an_unmapped_filter_is_a_disabled_placeholder_that_keeps_its_items() {
        let planned = planned();
        let clip = &planned.document.clips[3];
        let placeholder = clip
            .effects
            .iter()
            .find(|effect| effect.id == PLACEHOLDER_ID)
            .expect("placeholder");
        assert!(!placeholder.enabled);
        assert_eq!(placeholder.name, "点滅して登場");
        assert_eq!(placeholder.params["aup2Items"]["周期"], Value::from("8.00"));
        assert!(
            planned
                .notes
                .iter()
                .any(|note| note.contains("点滅して登場") && note.contains("placeholder"))
        );
    }

    #[test]
    fn an_animated_value_becomes_two_keyframes_with_the_mapped_easing() {
        let data = "[project]\nversion=2001901\n[scene.0]\nscene=0\nvideo.width=1280\n\
                    video.height=720\nvideo.rate=30\n\
                    [0]\nlayer=0\nframe=0,29\n\
                    [0.0]\neffect.name=テキスト\nテキスト=x\n\
                    [0.1]\neffect.name=標準描画\n\
                    X=-100.00,0.00,100.00,直線移動,0\n\
                    Z軸回転=0.00,90.00,補間移動,0\n\
                    透明度=0.00,100.00,瞬間移動,0\n\
                    拡大率=100.00,50.00,回転,4|angle\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        let clip = &planned.document.clips[0];
        let transform = clip
            .effects
            .iter()
            .find(|effect| effect.id == "transform")
            .expect("transform");
        let x = &transform.keyframes.as_ref().expect("keyframes")["x"];
        assert_eq!(x["start"]["value"], Value::from(-100.0));
        assert_eq!(x["start"]["interp"], Value::from("linear"));
        assert_eq!(x["points"][0]["frame"], Value::from(29));
        assert_eq!(x["points"][0]["value"], Value::from(100.0));
        let rotation = &transform.keyframes.as_ref().unwrap()["rotationZ"];
        assert_eq!(
            rotation["points"][0]["interp"],
            Value::from("ease_in_out_cubic")
        );
        // Opacity is converted per endpoint, not after interpolating transparency.
        let opacity = &transform.keyframes.as_ref().unwrap()["opacity"];
        assert_eq!(opacity["start"]["value"], Value::from(1.0));
        assert_eq!(opacity["points"][0]["value"], Value::from(0.0));
        assert_eq!(opacity["start"]["interp"], Value::from("none"));
        // A motion this build cannot reproduce keeps only its first value.
        assert_eq!(transform.params["scale"], Value::from(100.0));
        assert!(!transform.keyframes.as_ref().unwrap().contains_key("scale"));
        // The document must still be one the project reader and render planner accept.
        let bytes = serde_json::to_vec(&planned.document).expect("serialize");
        crate::project_io::ProjectSession::from_json(&bytes).expect("valid document");
        freya_nle_core::api::SceneRenderPlan::from_document(&planned.document, 1)
            .expect("render plan");
    }

    #[test]
    fn known_filters_map_and_unknown_ones_stay_placeholders() {
        let data = "[project]\nversion=2001901\n[scene.0]\nscene=0\n\
                    video.width=640\nvideo.height=480\nvideo.rate=30\n\
                    [0]\nlayer=0\nframe=0,29\n\
                    [0.0]\neffect.name=テキスト\nテキスト=x\n\
                    [0.1]\neffect.name=標準描画\nX=0.00\n\
                    [0.2]\neffect.name=色調補正\n明るさ=120.00\nコントラスト=80.00\n\
                    色相=30.00\n輝度=100.00\n彩度=110.00\n飽和する=1.00\n\
                    [0.3]\neffect.name=フェード\nイン=0.50\nアウト=1.00\n\
                    [0.4]\neffect.name=クロマキー\n色相範囲=16.00\n基準色=00ff00\n\
                    [0.5]\neffect.name=ぼかし\neffect.disable=1\n範囲=8.00\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        let clip = &planned.document.clips[0];
        let correction = clip
            .effects
            .iter()
            .find(|effect| effect.id == "color_correction")
            .expect("colour correction");
        assert!(correction.enabled);
        assert_eq!(correction.params["brightness"], Value::from(120.0));
        assert_eq!(correction.params["contrast"], Value::from(80.0));
        assert_eq!(correction.params["hue"], Value::from(30.0));
        // 飽和する has no counterpart; the raw item is still on the effect.
        assert_eq!(
            correction.extra["aup2Items"]["飽和する"],
            Value::from("1.00")
        );
        // Seconds become frames at 30 fps.
        let fade = clip
            .effects
            .iter()
            .find(|effect| effect.id == "fade")
            .expect("fade");
        assert_eq!(fade.params["fadeInDuration"], Value::from(15.0));
        assert_eq!(fade.params["fadeOutDuration"], Value::from(30.0));
        // A filter whose model differs stays a disabled placeholder.
        assert!(clip.effects.iter().any(|effect| {
            effect.id == PLACEHOLDER_ID && effect.name == "クロマキー" && !effect.enabled
        }));
        // A mapped filter keeps the disabled flag the project set.
        let blur = clip
            .effects
            .iter()
            .find(|effect| effect.id == "blur")
            .expect("blur");
        assert!(!blur.enabled);
    }

    #[test]
    fn object_routing_flags_survive_on_the_clip() {
        let data = "[project]\nversion=2001901\n[scene.0]\nscene=0\n\
                    video.width=640\nvideo.height=480\nvideo.rate=30\n\
                    [0]\nlayer=2\nframe=0,9\nfocus=1\ncamera=1\nclipping=1\n\
                    clipping.upper=0\ngroup.control=3\nlabel=見出し\n\
                    [0.0]\neffect.name=テキスト\nテキスト=x\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        assert!(project.objects[0].flag("camera"));
        assert!(!project.objects[0].flag("clipping.upper"));
        assert_eq!(project.objects[0].value("group.control"), Some("3"));
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        let clip = &planned.document.clips[0];
        assert_eq!(clip.layer, 2);
        assert!(!clip.clip_by_upper_object);
        assert_eq!(clip.extra["aup2.camera"], Value::from("1"));
        assert_eq!(clip.extra["aup2.clipping"], Value::from("1"));
        assert_eq!(clip.extra["aup2.group.control"], Value::from("3"));
        assert_eq!(clip.extra["aup2.label"], Value::from("見出し"));
        assert_eq!(clip.extra["aup2.focus"], Value::from("1"));
    }

    #[test]
    fn clipping_upper_becomes_the_clip_by_upper_flag() {
        let data = "[project]\nversion=2001901\n[scene.0]\nscene=0\n\
                    video.width=640\nvideo.height=480\nvideo.rate=30\n\
                    [0]\nlayer=1\nframe=0,9\nclipping.upper=1\n\
                    [0.0]\neffect.name=テキスト\nテキスト=x\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        assert!(planned.document.clips[0].clip_by_upper_object);
    }

    #[test]
    fn a_combined_media_object_becomes_a_video_clip() {
        let data = "[project]\nversion=2001901\n[scene.0]\nscene=0\n\
                    video.width=640\nvideo.height=480\nvideo.rate=30\n\
                    [0]\nlayer=0\nframe=0,59\n\
                    [0.0]\neffect.name=映像再生\nファイル=素材\\a.mp4\n\
                    再生位置=10.00\n再生速度=50.00\n音量=80.00\n\
                    [0.1]\neffect.name=標準描画\nX=5.00\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        let clip = &planned.document.clips[0];
        assert_eq!(clip.clip_type, "video");
        let video = clip
            .effects
            .iter()
            .find(|effect| effect.id == "video")
            .expect("video effect");
        assert_eq!(video.params["path"], Value::from("素材\\a.mp4"));
        assert_eq!(video.params["startFrame"], Value::from(10.0));
        assert_eq!(video.params["speed"], Value::from(50.0));
        assert!(
            planned
                .notes
                .iter()
                .any(|note| note.contains("映像再生") && note.contains("audio"))
        );
        let mute = clip
            .effects
            .iter()
            .find(|effect| effect.id == "audio")
            .expect("muted audio");
        assert_eq!(mute.params["mute"], Value::Bool(true));
    }

    #[test]
    fn a_group_control_filter_object_becomes_a_control_clip() {
        let data = "[project]\nversion=2011300\n[scene.0]\nscene=0\n\
                    video.width=1920\nvideo.height=1080\nvideo.rate=30\n\
                    [0]\nlayer=3\nframe=0,89\n\
                    [0.0]\neffect.name=グループ制御\nX=10.00\nY=0.12\nZ=0.00\n\
                    X軸回転=0.00\nY軸回転=0.00\nZ軸回転=90.00\n\
                    拡大率=110.000,100.000,100.000,直線移動,0\n対象レイヤー数=2\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        let clip = &planned.document.clips[0];
        assert_eq!(clip.clip_type, "GroupControl");
        assert_eq!(clip.layer, 3);
        assert_eq!(clip.duration, 90);
        let control = &clip.effects[0];
        assert_eq!(control.id, "GroupControl");
        assert_eq!(control.params["x"], Value::from(10.0));
        assert_eq!(control.params["z"], Value::from(0.0));
        assert_eq!(control.params["rotationZ"], Value::from(90.0));
        assert_eq!(control.params["layerCount"].as_f64(), Some(2.0));
        // 拡大率 carries a section value before the motion token; the animation still reads
        // its first and last value from the ends.
        let scale = &control.keyframes.as_ref().expect("keyframes")["scale"];
        assert_eq!(scale["start"]["value"], Value::from(110.0));
        assert_eq!(scale["points"][0]["value"], Value::from(100.0));
        let bytes = serde_json::to_vec(&planned.document).expect("serialize");
        crate::project_io::ProjectSession::from_json(&bytes).expect("valid document");
    }

    #[test]
    fn a_camera_filter_object_becomes_a_camera_clip() {
        let data = "[project]\nversion=2011300\n[scene.0]\nscene=0\n\
                    video.width=1920\nvideo.height=1080\nvideo.rate=30\n\
                    [0]\nlayer=0\nframe=0,287\n\
                    [0.0]\neffect.name=カメラ制御\nX=-1660.00\nY=-6800.00\nZ=-7710.00\n\
                    目標X=-600.00\n目標Y=510.00\n目標Z=0.00\n傾き=-75.00\n\
                    深度ぼけ=0.00\n視野角=27.85\n対象レイヤー数=0\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        let clip = &planned.document.clips[0];
        assert_eq!(clip.clip_type, "camera_control");
        assert_eq!(clip.duration, 288);
        let camera = &clip.effects[0];
        assert_eq!(camera.params["x"], Value::from(-1660.0));
        assert_eq!(camera.params["tx"], Value::from(-600.0));
        assert_eq!(camera.params["ty"], Value::from(510.0));
        assert_eq!(camera.params["roll"], Value::from(-75.0));
        assert_eq!(camera.params["fov"], Value::from(27.85));
        // 0 means every layer below, so the control must cover the whole timeline.
        assert_eq!(camera.params["layerCount"].as_f64(), Some(512.0));
        let bytes = serde_json::to_vec(&planned.document).expect("serialize");
        crate::project_io::ProjectSession::from_json(&bytes).expect("valid document");
    }

    #[test]
    fn a_filter_object_becomes_a_frame_buffer_clip() {
        let data = "[project]\nversion=2011300\n[scene.0]\nscene=0\n\
                    video.width=1280\nvideo.height=720\nvideo.rate=30\n\
                    [0]\nlayer=4\nframe=0,29\n\
                    [0.0]\neffect.name=フィルタオブジェクト\n\
                    [0.1]\neffect.name=斜めクリッピング\n中心X=100.00\n中心Y=0.00\n\
                    角度=330.00\n幅=0\nぼかし=160\n\
                    [1]\nlayer=5\nframe=0,29\n\
                    [1.0]\neffect.name=斜めクリッピング\n中心X=0.00\n角度=45.00\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        let wrapper = &planned.document.clips[0];
        assert_eq!(wrapper.clip_type, "frame_buffer");
        assert_eq!(wrapper.effects[0].id, "frame_buffer");
        let clip = wrapper
            .effects
            .iter()
            .find(|effect| effect.id == "diagonal_clipping")
            .expect("diagonal clipping");
        assert_eq!(clip.params["centerX"], Value::from(100.0));
        assert_eq!(clip.params["angle"], Value::from(330.0));
        assert_eq!(clip.params["blur"], Value::from(160.0));
        // A filter object written without the wrapper is still a filter object.
        let standalone = &planned.document.clips[1];
        assert_eq!(standalone.clip_type, "frame_buffer");
        assert!(
            standalone
                .effects
                .iter()
                .any(|effect| effect.id == "diagonal_clipping")
        );
    }

    #[test]
    fn an_aviutl2_animation_entry_becomes_a_script_effect() {
        let package = tempfile::tempdir().expect("package");
        std::fs::write(
            package.path().join("script.anm2"),
            "@点滅して登場\n--track0:時間,-5,5,1\n--track1:点滅間隔,1,5,1,1\n\
             --check0:点滅間隔を一定にする,0\n--value@pos:座標,{}\n\
             --select@direction:方向=1,上=0,下=1\n\
             --track@vx:速度,0,100,5\n--check@mask:遮罩,0\nobj.alpha = 0\n\n\
             @震える\n--track0:振幅,0,500,5\n\
             obj.ox = obj.ox + rand(-obj.track0, obj.track0, 0)\n",
        )
        .expect("script");
        let scripts = ScriptCatalog::scan(package.path());
        let data = "[project]\nversion=2011300\n[scene.0]\nscene=0\n\
                    video.width=640\nvideo.height=480\nvideo.rate=30\n\
                    [0]\nlayer=1\nframe=0,29\n\
                    [0.0]\neffect.name=点滅して登場\n時間=0.30\n点滅間隔=2\n\
                    点滅間隔を一定にする=1\n座標=1;os.execute('x')\n\
                    [1]\nlayer=2\nframe=0,29\n\
                    [1.0]\neffect.name=テキスト\nテキスト=x\n\
                    [1.1]\neffect.name=震える\n振幅=20.0\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned = plan_project(
            &project,
            &catalog,
            Some(&scripts),
            ProjectDefaults::default(),
        )
        .expect("plan");
        // The alias used as a filter object animates the composition below it.
        let wrapper = &planned.document.clips[0];
        assert_eq!(wrapper.clip_type, "frame_buffer");
        let script = wrapper
            .effects
            .iter()
            .find(|effect| effect.id == "aviutl_anm_script")
            .expect("animation script");
        assert_eq!(script.params["track0"], Value::from(0.3));
        assert_eq!(script.params["track1"], Value::from(2.0));
        assert_eq!(script.params["check0"], Value::Bool(true));
        assert!(
            script.params["scriptBody"]
                .as_str()
                .is_some_and(|body| body.contains("obj.alpha"))
        );
        let dialog = script.params["scriptDialog"].as_str().unwrap_or_default();
        assert!(dialog.contains("pos={}"), "{dialog}");
        assert!(dialog.contains("direction=1"), "{dialog}");
        assert!(!dialog.contains("os.execute"), "{dialog}");
        assert_eq!(script.params["exoTracks"]["vx"], Value::from(5.0));
        assert_eq!(script.params["exoChecks"]["mask"], Value::Bool(false));
        // On a media object it attaches to that clip.
        let text = &planned.document.clips[1];
        let shake = text
            .effects
            .iter()
            .find(|effect| effect.id == "aviutl_anm_script")
            .expect("shake script");
        assert_eq!(shake.params["track0"], Value::from(20.0));
        let bytes = serde_json::to_vec(&planned.document).expect("serialize");
        crate::project_io::ProjectSession::from_json(&bytes).expect("valid document");
    }

    #[test]
    fn the_scene_the_editor_was_showing_is_selected() {
        let data = "[project]\ndisplay.scene=1\n[scene.0]\nscene=0\nname=First\n\
                    [scene.1]\nscene=1\nname=Second\n\
                    [0]\nlayer=0\nframe=0,9\n[0.0]\neffect.name=テキスト\nテキスト=x\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        assert_eq!(planned.selected_scene, 2);
        assert_eq!(planned.document.scenes.len(), 2);
    }

    #[test]
    fn only_plain_decimal_project_values_enter_the_dialog() {
        assert!(safe_script_literal("12"));
        assert!(safe_script_literal("-1.5"));
        assert!(safe_script_literal(".5"));
        assert!(safe_script_literal("true"));
        assert!(safe_script_literal("{}"));
        assert!(!safe_script_literal("+1"));
        assert!(!safe_script_literal("NaN"));
        assert!(!safe_script_literal("inf"));
        assert!(!safe_script_literal("1;os.execute('x')"));
        assert!(!safe_script_literal("1.2.3"));
    }

    #[test]
    fn a_padded_colour_is_normalized_before_formatting() {
        let data = "[project]\n[scene.0]\nscene=0\nvideo.width=640\nvideo.height=480\n\
                    [0]\nlayer=0\nframe=0,29\n[0.0]\neffect.name=テキスト\n\
                    テキスト=x\n文字色= ff0000 \n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        let text = planned.document.clips[0]
            .effects
            .iter()
            .find(|effect| effect.id == "text")
            .expect("text");
        assert_eq!(text.params["color"], Value::from("#ff0000"));
    }

    #[test]
    fn a_disabled_input_effect_is_imported_disabled() {
        let data = "[project]\n[scene.0]\nscene=0\nvideo.width=640\nvideo.height=480\n\
                    [0]\nlayer=0\nframe=0,29\n[0.0]\neffect.name=テキスト\n\
                    effect.disable=1\nテキスト=x\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        let text = planned.document.clips[0]
            .effects
            .iter()
            .find(|effect| effect.id == "text")
            .expect("text");
        assert!(!text.enabled);
    }

    #[test]
    fn a_zero_duration_fade_direction_stays_off() {
        let data = "[project]\n[scene.0]\nscene=0\nvideo.width=640\nvideo.height=480\n\
                    video.rate=30\n[0]\nlayer=0\nframe=0,29\n[0.0]\neffect.name=テキスト\n\
                    テキスト=x\n[0.1]\neffect.name=フェード\nイン=0\nアウト=0.50\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        let fade = planned.document.clips[0]
            .effects
            .iter()
            .find(|effect| effect.id == "fade")
            .expect("fade");
        assert_eq!(fade.params["fadeIn"], Value::from(0.0));
        assert_eq!(fade.params["fadeInDuration"], Value::from(1.0));
        assert_eq!(fade.params["fadeOut"], Value::from(100.0));
        assert_eq!(fade.params["fadeOutDuration"], Value::from(15.0));
    }

    #[test]
    fn an_unknown_input_object_stays_a_placeholder_clip() {
        let data = "[project]\neffect=1\n[scene.0]\nscene=0\nvideo.width=640\nvideo.height=480\n\
                    [0]\nlayer=0\nframe=0,9\n[0.0]\neffect.name=謎のオブジェクト\n数=1\n";
        let project = freya_nle_core::exo::parse_aup2(data.as_bytes()).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned =
            plan_project(&project, &catalog, None, ProjectDefaults::default()).expect("plan");
        let clip = &planned.document.clips[0];
        assert_eq!(clip.clip_type, "aup2.謎のオブジェクト");
        assert!(clip.effects.iter().all(|effect| !effect.enabled));
    }
}
