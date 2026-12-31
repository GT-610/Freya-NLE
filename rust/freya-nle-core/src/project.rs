use crate::keyframe_document::parse_hex_color;
use crate::policy::canonical_playback_mode;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use std::collections::{BTreeMap, BTreeSet};

const MIN_PROJECT_VERSION: i32 = 1;
const MAX_PROJECT_VERSION: i32 = 3;
const DEFAULT_WIDTH: i32 = 1920;
const DEFAULT_HEIGHT: i32 = 1080;
const DEFAULT_SAMPLE_RATE: i32 = 48_000;
const DEFAULT_TOTAL_FRAMES: i32 = 300;
pub(crate) const DEFAULT_FPS: f64 = 60.0;
const MAX_DIMENSION: i32 = 32_768;
const MAX_FPS: f64 = 1_000.0;
const MAX_SAMPLE_RATE: i32 = 192_000;
const MAX_GRID_BPM: f64 = 1_000.0;
const MAX_GRID_OFFSET: f64 = 86_400.0;
const MAX_GRID_INTERVAL: i32 = 1_000_000;
const MAX_GRID_SUBDIVISION: i32 = 128;
const MAX_MAGNETIC_SNAP_RANGE: i32 = 100;
/// Longest note a frame mark may carry, counted in characters so a note made of
/// multi-byte text cannot exceed it by accident.
pub const MAX_MARK_NOTE_CHARS: usize = 512;
/// Longest label a scene may carry; backslash-separated paths fit in this too.
pub const MAX_SCENE_LABEL_CHARS: usize = 64;
/// Longest name a layer setting may carry, counted the same way.
pub const MAX_LAYER_NAME_CHARS: usize = 64;
/// Plugin loader fields owned by the host's scanned catalog. Projects,
/// fragments, history snapshots and hydration must all treat these as
/// untrusted input and restore them only from a discovery result.
pub const HOST_OWNED_AUDIO_PLUGIN_KEYS: [&str; 10] = [
    "hostBackend",
    "path",
    "format",
    "nativeId",
    "label",
    "uniqueId",
    "index",
    "carlaNativeLibrary",
    "carlaHostLibrary",
    "carlaResourceDir",
];
/// Largest per-layer coordinate offset, in pixels. AviUtl2's layer settings are
/// free numeric fields; the bound only keeps a malformed document from
/// producing coordinates a float cannot render.
pub const MAX_LAYER_OFFSET: f64 = 100_000.0;
/// Largest per-layer volume multiplier, as a percentage.
pub const MAX_LAYER_VOLUME_PERCENT: f64 = 500.0;
pub const MAX_TIMELINE_LAYERS: i32 = 512;
pub const MAX_TIMELINE_LAYER: i32 = MAX_TIMELINE_LAYERS - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectError {
    InvalidJson,
    UnsupportedVersion,
}

pub type ExtraFields = BTreeMap<String, Value>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectDocument {
    pub version: i32,
    pub settings: ProjectSettings,
    pub scenes: Vec<SceneDocument>,
    pub clips: Vec<ClipDocument>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectSettings {
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    #[serde(rename = "sampleRate")]
    pub sample_rate: i32,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneDocument {
    pub id: i32,
    pub name: String,
    /// Optional organisational label. AviUtl2 lets a scene sit under a
    /// backslash-separated label path so the scene list can be filtered.
    #[serde(default)]
    pub label: String,
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    pub start: i32,
    pub duration: i32,
    #[serde(rename = "nestedDuration")]
    pub nested_duration: i32,
    #[serde(rename = "lockedLayers")]
    pub locked_layers: Vec<i32>,
    #[serde(rename = "hiddenLayers")]
    pub hidden_layers: Vec<i32>,
    #[serde(rename = "gridMode")]
    pub grid_mode: String,
    #[serde(rename = "gridBpm")]
    pub grid_bpm: f64,
    #[serde(rename = "gridOffset")]
    pub grid_offset: f64,
    #[serde(rename = "gridInterval")]
    pub grid_interval: i32,
    #[serde(rename = "gridSubdivision")]
    pub grid_subdivision: i32,
    #[serde(rename = "enableSnap")]
    pub enable_snap: bool,
    #[serde(rename = "magneticSnapRange")]
    pub magnetic_snap_range: i32,
    /// Frame marks on this scene's timeline. Empty for documents written before
    /// marks existed; the normalizer sorts and de-duplicates whatever is read.
    #[serde(default)]
    pub marks: Vec<SceneMark>,
    /// Per-layer names, colours and offsets. Only layers that differ from the
    /// defaults need an entry, so an untouched scene stores nothing here.
    #[serde(rename = "layerSettings", default)]
    pub layer_settings: Vec<LayerSettingDocument>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One layer's identity and offset, matching AviUtl2's レイヤー設定 surface.
///
/// The offsets apply to every media object on the layer; control objects keep
/// their own coordinates. The volume multiplies the audio volume of every media
/// object on the layer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayerSettingDocument {
    pub layer: i32,
    #[serde(default)]
    pub name: String,
    /// `#rrggbb` or `#aarrggbb`, or empty for the editor's default background.
    #[serde(default)]
    pub background: String,
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    #[serde(default)]
    pub z: f64,
    #[serde(rename = "volumePercent", default = "default_layer_volume_percent")]
    pub volume_percent: f64,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

fn default_layer_volume_percent() -> f64 {
    100.0
}

/// One frame mark: a frame number and the note the user attached to it.
///
/// Marks live on the scene rather than the project because each scene owns its
/// own frame range; the timeline edits one scene at a time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneMark {
    pub frame: i32,
    #[serde(default)]
    pub note: String,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipDocument {
    pub id: i32,
    #[serde(rename = "sceneId")]
    pub scene_id: i32,
    #[serde(rename = "type")]
    pub clip_type: String,
    pub start: i32,
    pub duration: i32,
    pub layer: i32,
    #[serde(rename = "clipByUpperObject")]
    pub clip_by_upper_object: bool,
    /// Objects that share a group id move together, like AviUtl2's
    /// `オブジェクトのグループ化`. The id is project-wide and a group is only
    /// meaningful inside one scene.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<i32>,
    pub params: Map<String, Value>,
    #[serde(rename = "audioPlugins")]
    pub audio_plugins: Vec<AudioPluginDocument>,
    pub effects: Vec<EffectDocument>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioPluginDocument {
    pub id: String,
    pub enabled: bool,
    pub params: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyframes: Option<Map<String, Value>>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectDocument {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub params: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyframes: Option<Map<String, Value>>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

fn integer(value: Option<&Value>, fallback: i32) -> i32 {
    let Some(number) = value.and_then(Value::as_number) else {
        return fallback;
    };
    if let Some(value) = number.as_i64().and_then(|value| i32::try_from(value).ok()) {
        return value;
    }
    let Some(value) = number.as_f64() else {
        return fallback;
    };
    if value.is_finite()
        && value.fract() == 0.0
        && value >= f64::from(i32::MIN)
        && value <= f64::from(i32::MAX)
    {
        value as i32
    } else {
        fallback
    }
}

fn floating(value: Option<&Value>, fallback: f64) -> f64 {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .unwrap_or(fallback)
}

fn boolean(value: Option<&Value>, fallback: bool) -> bool {
    value.and_then(Value::as_bool).unwrap_or(fallback)
}

fn string(value: Option<&Value>, fallback: &str) -> String {
    value.and_then(Value::as_str).unwrap_or(fallback).to_owned()
}

fn object(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn array(value: Option<&Value>) -> Vec<Value> {
    value.and_then(Value::as_array).cloned().unwrap_or_default()
}

fn set_integer(map: &mut Map<String, Value>, key: &str, value: i32) {
    map.insert(key.to_owned(), Value::Number(Number::from(value)));
}

fn set_floating(map: &mut Map<String, Value>, key: &str, value: f64) {
    let value = if value.is_finite() { value } else { 0.0 };
    let number = Number::from_f64(value).unwrap_or(Number::from(0));
    map.insert(key.to_owned(), Value::Number(number));
}

fn set_boolean(map: &mut Map<String, Value>, key: &str, value: bool) {
    map.insert(key.to_owned(), Value::Bool(value));
}

fn set_string(map: &mut Map<String, Value>, key: &str, value: String) {
    map.insert(key.to_owned(), Value::String(value));
}

fn bounded_positive(value: i32, maximum: i32, fallback: i32) -> i32 {
    if value <= 0 || value > maximum {
        fallback
    } else {
        value
    }
}

fn bounded_positive_f64(value: f64, maximum: f64, fallback: f64) -> f64 {
    if !value.is_finite() || value <= 0.0 || value > maximum {
        fallback
    } else {
        value
    }
}

fn normalize_layers(value: Option<&Value>) -> Value {
    let mut layers = BTreeSet::new();
    for layer in array(value) {
        let index = integer(Some(&layer), -1);
        if (0..=MAX_TIMELINE_LAYER).contains(&index) {
            layers.insert(index);
        }
    }
    Value::Array(
        layers
            .into_iter()
            .map(|layer| Value::Number(Number::from(layer)))
            .collect(),
    )
}

fn normalize_marks(value: Option<&Value>) -> Value {
    let mut marks = array(value)
        .into_iter()
        .filter_map(|mark| {
            let mark = object(Some(&mark));
            let frame = integer(mark.get("frame"), -1);
            if frame < 0 {
                return None;
            }
            Some((frame, mark))
        })
        .collect::<Vec<_>>();
    // Stable sort keeps the first note when two entries name the same frame, so
    // a duplicated mark never reorders the ones around it.
    marks.sort_by_key(|(frame, _)| *frame);
    let mut seen = BTreeSet::new();
    let marks = marks
        .into_iter()
        .filter_map(|(frame, mut mark)| {
            if !seen.insert(frame) {
                return None;
            }
            let note = string(mark.get("note"), "")
                .chars()
                .take(MAX_MARK_NOTE_CHARS)
                .collect::<String>();
            set_integer(&mut mark, "frame", frame);
            set_string(&mut mark, "note", note);
            Some(Value::Object(mark))
        })
        .collect::<Vec<_>>();
    Value::Array(marks)
}

/// Canonical `#rrggbb`/`#aarrggbb` for a colour a document field accepts, or
/// `None` when the text is not one of those forms.
///
/// Layer backgrounds use this so the stored value and the interface agree on
/// what a valid colour looks like; the colour pickers in the settings dialog
/// reuse it.
pub fn normalize_hex_color(value: &str) -> Option<String> {
    let [alpha, red, green, blue] = parse_hex_color(value.trim())?;
    Some(if alpha == 255 {
        format!("#{red:02x}{green:02x}{blue:02x}")
    } else {
        format!("#{alpha:02x}{red:02x}{green:02x}{blue:02x}")
    })
}

fn normalize_layer_background(value: &str) -> String {
    normalize_hex_color(value).unwrap_or_default()
}

fn normalize_layer_settings(value: Option<&Value>) -> Value {
    let mut layers = array(value)
        .into_iter()
        .filter_map(|setting| {
            let setting = object(Some(&setting));
            let layer = integer(setting.get("layer"), -1);
            if !(0..=MAX_TIMELINE_LAYER).contains(&layer) {
                return None;
            }
            Some((layer, setting))
        })
        .collect::<Vec<_>>();
    // Stable sort keeps the first entry when a document repeats a layer.
    layers.sort_by_key(|(layer, _)| *layer);
    let mut seen = BTreeSet::new();
    let layers = layers
        .into_iter()
        .filter_map(|(layer, mut setting)| {
            if !seen.insert(layer) {
                return None;
            }
            let name = string(setting.get("name"), "");
            let name = name
                .trim()
                .chars()
                .take(MAX_LAYER_NAME_CHARS)
                .collect::<String>();
            let background = normalize_layer_background(&string(setting.get("background"), ""));
            let offset = |key: &str| {
                floating(setting.get(key), 0.0).clamp(-MAX_LAYER_OFFSET, MAX_LAYER_OFFSET)
            };
            let x = offset("x");
            let y = offset("y");
            let z = offset("z");
            let volume_percent =
                floating(setting.get("volumePercent"), default_layer_volume_percent())
                    .clamp(0.0, MAX_LAYER_VOLUME_PERCENT);
            // An entry that says nothing keeps the file small; one that carries
            // extension fields is kept so a plug-in's data survives a save.
            let extension = setting.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "layer" | "name" | "background" | "x" | "y" | "z" | "volumePercent"
                )
            });
            if name.is_empty()
                && background.is_empty()
                && x == 0.0
                && y == 0.0
                && z == 0.0
                && volume_percent == default_layer_volume_percent()
                && !extension
            {
                return None;
            }
            set_integer(&mut setting, "layer", layer);
            set_string(&mut setting, "name", name);
            set_string(&mut setting, "background", background);
            set_floating(&mut setting, "x", x);
            set_floating(&mut setting, "y", y);
            set_floating(&mut setting, "z", z);
            set_floating(&mut setting, "volumePercent", volume_percent);
            Some(Value::Object(setting))
        })
        .collect::<Vec<_>>();
    Value::Array(layers)
}

fn normalize_settings(root: &mut Map<String, Value>) -> (i32, i32, f64, i32) {
    let mut settings = object(root.get("settings"));
    let width = bounded_positive(
        integer(settings.get("width"), DEFAULT_WIDTH),
        MAX_DIMENSION,
        DEFAULT_WIDTH,
    );
    let height = bounded_positive(
        integer(settings.get("height"), DEFAULT_HEIGHT),
        MAX_DIMENSION,
        DEFAULT_HEIGHT,
    );
    let fps = bounded_positive_f64(
        floating(settings.get("fps"), DEFAULT_FPS),
        MAX_FPS,
        DEFAULT_FPS,
    );
    let sample_rate = bounded_positive(
        integer(settings.get("sampleRate"), DEFAULT_SAMPLE_RATE),
        MAX_SAMPLE_RATE,
        DEFAULT_SAMPLE_RATE,
    );

    set_integer(&mut settings, "width", width);
    set_integer(&mut settings, "height", height);
    set_floating(&mut settings, "fps", fps);
    set_integer(&mut settings, "sampleRate", sample_rate);
    root.insert("settings".to_owned(), Value::Object(settings));
    (width, height, fps, sample_rate)
}

fn normalize_scenes(
    root: &mut Map<String, Value>,
    version: i32,
    project_width: i32,
    project_height: i32,
    project_fps: f64,
) {
    let scenes = array(root.get("scenes"))
        .into_iter()
        .map(|scene| {
            let mut scene = object(Some(&scene));
            let id = integer(scene.get("id"), 0);
            let name = string(scene.get("name"), "");
            let label = string(scene.get("label"), "")
                .trim()
                .chars()
                .take(MAX_SCENE_LABEL_CHARS)
                .collect::<String>();
            let width = bounded_positive(
                integer(scene.get("width"), project_width),
                MAX_DIMENSION,
                project_width,
            );
            let height = bounded_positive(
                integer(scene.get("height"), project_height),
                MAX_DIMENSION,
                project_height,
            );
            let fps = bounded_positive_f64(
                floating(scene.get("fps"), project_fps),
                MAX_FPS,
                project_fps,
            );
            let total_frames = bounded_positive(
                integer(scene.get("duration"), DEFAULT_TOTAL_FRAMES),
                i32::MAX,
                DEFAULT_TOTAL_FRAMES,
            );
            let nested_duration = if version >= 3 {
                integer(scene.get("nestedDuration"), 0).max(0)
            } else {
                0
            };
            let grid_bpm = if version >= 3 {
                bounded_positive_f64(floating(scene.get("gridBpm"), 120.0), MAX_GRID_BPM, 120.0)
            } else {
                120.0
            };
            let grid_offset = if version >= 3 {
                let value = floating(scene.get("gridOffset"), 0.0);
                if !(0.0..=MAX_GRID_OFFSET).contains(&value) {
                    0.0
                } else {
                    value
                }
            } else {
                0.0
            };
            let grid_interval = if version >= 3 {
                bounded_positive(
                    integer(scene.get("gridInterval"), 10),
                    MAX_GRID_INTERVAL,
                    10,
                )
            } else {
                10
            };
            let grid_subdivision = if version >= 3 {
                bounded_positive(
                    integer(scene.get("gridSubdivision"), 4),
                    MAX_GRID_SUBDIVISION,
                    4,
                )
            } else {
                4
            };
            let magnetic_snap_range = if version >= 3 {
                bounded_positive(
                    integer(scene.get("magneticSnapRange"), 10),
                    MAX_MAGNETIC_SNAP_RANGE,
                    10,
                )
            } else {
                10
            };
            let start = integer(scene.get("start"), 0);

            set_integer(&mut scene, "id", id);
            set_string(&mut scene, "name", name);
            set_string(&mut scene, "label", label);
            set_integer(&mut scene, "width", width);
            set_integer(&mut scene, "height", height);
            set_floating(&mut scene, "fps", fps);
            set_integer(&mut scene, "start", start);
            set_integer(&mut scene, "duration", total_frames);
            set_integer(&mut scene, "nestedDuration", nested_duration);
            scene.insert(
                "lockedLayers".to_owned(),
                if version >= 3 {
                    normalize_layers(scene.get("lockedLayers"))
                } else {
                    Value::Array(Vec::new())
                },
            );
            scene.insert(
                "hiddenLayers".to_owned(),
                if version >= 3 {
                    normalize_layers(scene.get("hiddenLayers"))
                } else {
                    Value::Array(Vec::new())
                },
            );
            let grid_mode = if version >= 3 {
                string(scene.get("gridMode"), "Auto")
            } else {
                "Auto".to_owned()
            };
            set_string(&mut scene, "gridMode", grid_mode);
            set_floating(&mut scene, "gridBpm", grid_bpm);
            set_floating(&mut scene, "gridOffset", grid_offset);
            set_integer(&mut scene, "gridInterval", grid_interval);
            set_integer(&mut scene, "gridSubdivision", grid_subdivision);
            let enable_snap = version < 3 || boolean(scene.get("enableSnap"), true);
            set_boolean(&mut scene, "enableSnap", enable_snap);
            set_integer(&mut scene, "magneticSnapRange", magnetic_snap_range);
            // Marks are read for every document version: an older file simply has
            // none, and a document that round-trips through an older build must not
            // lose marks just because its version number stayed low.
            scene.insert("marks".to_owned(), normalize_marks(scene.get("marks")));
            // Layer settings follow the same rule: read from every version and
            // normalized into an explicit array so the typed document always has
            // a valid list.
            scene.insert(
                "layerSettings".to_owned(),
                normalize_layer_settings(scene.get("layerSettings")),
            );
            Value::Object(scene)
        })
        .collect();
    root.insert("scenes".to_owned(), Value::Array(scenes));
}

fn normalize_audio_plugins(value: Option<&Value>) -> Value {
    let plugins = array(value)
        .into_iter()
        .filter_map(|plugin| {
            let mut plugin = object(Some(&plugin));
            let id = string(plugin.get("id"), "");
            if id.is_empty() {
                return None;
            }
            let enabled = boolean(plugin.get("enabled"), true);
            set_string(&mut plugin, "id", id);
            set_boolean(&mut plugin, "enabled", enabled);
            plugin.insert(
                "params".to_owned(),
                Value::Object(object(plugin.get("params"))),
            );
            if plugin.contains_key("keyframes") {
                plugin.insert(
                    "keyframes".to_owned(),
                    Value::Object(object(plugin.get("keyframes"))),
                );
            }
            // Plugin loader metadata is host-owned, not project-owned. A project
            // may remember which plugin it used, but the native library path,
            // backend and identifiers are restored from the installed plugin
            // catalog during hydration. Leaving serialized values here would
            // let an untrusted project point the audio host at an arbitrary
            // local library when the project is opened or played.
            for key in HOST_OWNED_AUDIO_PLUGIN_KEYS {
                plugin.remove(key);
            }
            Some(Value::Object(plugin))
        })
        .collect();
    Value::Array(plugins)
}

fn normalize_playback_value(value: &mut Value) {
    if let Some(canonical) = value.as_str().and_then(canonical_playback_mode) {
        *value = Value::String(canonical.to_owned());
    }
}

fn normalize_playback_track(track: &mut Value) {
    let normalize_point = |point: &mut Value| {
        if let Some(value) = point
            .as_object_mut()
            .and_then(|point| point.get_mut("value"))
        {
            normalize_playback_value(value);
        }
    };
    if let Some(points) = track.as_array_mut() {
        for point in points {
            normalize_point(point);
        }
        return;
    }
    let Some(track) = track.as_object_mut() else {
        return;
    };
    if let Some(start) = track.get_mut("start") {
        normalize_point(start);
    }
    if let Some(points) = track.get_mut("points").and_then(Value::as_array_mut) {
        for point in points {
            normalize_point(point);
        }
    }
}

fn normalize_playback_parameters(effect_id: &str, params: &mut Map<String, Value>) {
    if !matches!(effect_id, "audio" | "video") {
        return;
    }
    if let Some(value) = params.get_mut("playMode") {
        normalize_playback_value(value);
    }
}

fn normalize_effects(value: Option<&Value>) -> Value {
    let effects = array(value)
        .into_iter()
        .map(|effect| {
            let mut effect = object(Some(&effect));
            let id = match string(effect.get("id"), "").as_str() {
                "camera" => "camera_control".to_owned(),
                id => id.to_owned(),
            };
            let name = string(effect.get("name"), "");
            let enabled = boolean(effect.get("enabled"), true);
            let is_media_effect = matches!(id.as_str(), "audio" | "video");
            set_string(&mut effect, "id", id.clone());
            set_string(&mut effect, "name", name);
            set_boolean(&mut effect, "enabled", enabled);
            let mut params = object(effect.get("params"));
            normalize_playback_parameters(&id, &mut params);
            // Legacy ExEdit projects only kept raw groups. Materialize editable
            // parameters once, without replacing edits or losing the original EXO.
            if matches!(id.as_str(), "aviutl_script" | "aviutl_anm_script") {
                for (key, value) in crate::exo::script_track_values(params.get("exoTracks")) {
                    params.entry(key).or_insert_with(|| Value::from(value));
                }
                for (key, value) in crate::exo::script_check_values(params.get("exoChecks")) {
                    params.entry(key).or_insert(Value::Bool(value));
                }
            }
            effect.insert("params".to_owned(), Value::Object(params));
            if effect.contains_key("keyframes") {
                let mut keyframes = object(effect.get("keyframes"));
                if is_media_effect && let Some(track) = keyframes.get_mut("playMode") {
                    normalize_playback_track(track);
                }
                effect.insert("keyframes".to_owned(), Value::Object(keyframes));
            }
            Value::Object(effect)
        })
        .collect();
    Value::Array(effects)
}

fn normalize_clips(root: &mut Map<String, Value>) {
    let clips = array(root.get("clips"))
        .into_iter()
        .map(|clip| {
            let mut clip = object(Some(&clip));
            let clip_type = match string(clip.get("type"), "").as_str() {
                "camera" => "camera_control".to_owned(),
                value => value.to_owned(),
            };
            let id = integer(clip.get("id"), 0);
            let scene_id = integer(clip.get("sceneId"), 0);
            let start = integer(clip.get("start"), 0);
            let duration = integer(clip.get("duration"), 0);
            let layer = integer(clip.get("layer"), 0).clamp(0, MAX_TIMELINE_LAYER);
            let clip_by_upper_object = boolean(clip.get("clipByUpperObject"), false);
            let group = clip
                .get("group")
                .and_then(Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .filter(|value| *value >= 0);
            set_integer(&mut clip, "id", id);
            set_integer(&mut clip, "sceneId", scene_id);
            set_string(&mut clip, "type", clip_type);
            set_integer(&mut clip, "start", start);
            set_integer(&mut clip, "duration", duration);
            set_integer(&mut clip, "layer", layer);
            set_boolean(&mut clip, "clipByUpperObject", clip_by_upper_object);
            match group {
                Some(group) => set_integer(&mut clip, "group", group),
                None => {
                    clip.remove("group");
                }
            }
            clip.insert(
                "params".to_owned(),
                Value::Object(object(clip.get("params"))),
            );
            clip.insert(
                "audioPlugins".to_owned(),
                normalize_audio_plugins(clip.get("audioPlugins")),
            );
            clip.insert("effects".to_owned(), normalize_effects(clip.get("effects")));
            Value::Object(clip)
        })
        .collect();
    root.insert("clips".to_owned(), Value::Array(clips));
}

pub(crate) fn parse_project_document(input: &[u8]) -> Result<ProjectDocument, ProjectError> {
    let mut root: Value = serde_json::from_slice(input).map_err(|_| ProjectError::InvalidJson)?;
    {
        let root = root.as_object_mut().ok_or(ProjectError::InvalidJson)?;
        let version = integer(root.get("version"), MIN_PROJECT_VERSION);
        if !(MIN_PROJECT_VERSION..=MAX_PROJECT_VERSION).contains(&version) {
            return Err(ProjectError::UnsupportedVersion);
        }
        set_integer(root, "version", version);
        let (width, height, fps, _) = normalize_settings(root);
        normalize_scenes(root, version, width, height, fps);
        normalize_clips(root);
    }
    serde_json::from_value(root).map_err(|_| ProjectError::InvalidJson)
}

#[cfg(test)]
fn normalize_project_json(input: &[u8]) -> Result<Vec<u8>, ProjectError> {
    let document = parse_project_document(input)?;
    serde_json::to_vec(&document).map_err(|_| ProjectError::InvalidJson)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalize(input: &str) -> Value {
        let bytes = normalize_project_json(input.as_bytes()).expect("valid project document");
        serde_json::from_slice(&bytes).expect("normalized JSON")
    }

    /// Parses, plans and evaluates without panicking, whichever way parsing goes.
    ///
    /// A damaged file must either be rejected or normalised into something the
    /// render plan can consume; neither path may panic, and the evaluation is
    /// included because that is where bad numbers would surface.
    fn assert_survives(bytes: &[u8]) -> bool {
        let Ok(document) = parse_project_document(bytes) else {
            return false;
        };
        let mut planned = false;
        for scene in &document.scenes {
            let Ok(mut plan) = crate::api::SceneRenderPlan::from_document(&document, scene.id)
            else {
                continue;
            };
            for frame in [0, 1, 57] {
                let plan_frame = plan.evaluate(frame);
                // A normalised document must not reach the compositor with
                // numbers it cannot use.
                for layer in &plan_frame.layers {
                    let transform = layer.transform;
                    assert!(
                        transform.x.is_finite()
                            && transform.y.is_finite()
                            && transform.z.is_finite()
                            && transform.scale_percent.is_finite()
                            && transform.opacity.is_finite()
                            && transform.aspect.is_finite()
                            && transform.rotation_x.is_finite()
                            && transform.rotation_y.is_finite()
                            && transform.rotation_z.is_finite()
                            && transform.pivot_x.is_finite()
                            && transform.pivot_y.is_finite()
                            && transform.pivot_z.is_finite(),
                        "a normalised document produced a non-finite transform: {transform:?}"
                    );
                    if let Some(shape) = &layer.shape {
                        assert!(
                            shape.width.is_finite()
                                && shape.height.is_finite()
                                && shape.sweep_degrees.is_finite()
                                && shape.rotation_degrees.is_finite(),
                            "a normalised document produced a non-finite shape: {shape:?}"
                        );
                    }
                    if let Some(text) = &layer.text {
                        assert!(
                            text.font_size.is_finite()
                                && text.letter_spacing.is_finite()
                                && text.runs.iter().all(|run| run.font_size.is_finite()),
                            "a normalised document produced non-finite text metrics"
                        );
                    }
                }
            }
            planned = true;
        }
        planned
    }

    #[test]
    fn malformed_project_documents_are_rejected_without_panicking() {
        let valid = serde_json::to_vec(&serde_json::json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 30.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 120}],
            "clips": [{
                "id": 1, "sceneId": 1, "type": "text", "start": 0, "duration": 60, "layer": 0,
                "effects": [{"id": "text", "params": {"text": "hello"}}]
            }]
        }))
        .expect("serialize the fixture");

        let mut corpus: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"{".to_vec(),
            b"{}".to_vec(),
            b"[]".to_vec(),
            b"null".to_vec(),
            b"{\"version\":3}".to_vec(),
            b"{\"version\":99}".to_vec(),
            vec![0xff, 0xfe, 0x00],
            serde_json::to_vec(&serde_json::json!({
                "version": 3,
                "settings": {"width": 0, "height": -5, "fps": 0.0, "sampleRate": -1},
                "scenes": [{"id": 1, "duration": -10, "lockedLayers": [-3, 999]}],
                "clips": [{"id": 1, "sceneId": 1, "type": "video", "start": -20,
                    "duration": -30, "layer": 100000, "effects": "not an array"}]
            }))
            .expect("serialize"),
            serde_json::to_vec(&serde_json::json!({
                "version": 3,
                "settings": {"width": 1e300, "height": 1e300, "fps": 1e300},
                "scenes": [{"id": 1, "duration": 1e300}],
                "clips": [{"id": 1, "sceneId": 1, "type": "rect", "start": 0, "duration": 10,
                    "layer": 0, "effects": [{"id": "transform", "params": {"x": 1e300, "scale": -1e300}}]}]
            }))
            .expect("serialize"),
        ];
        // Every truncation of a valid document, which is what a half-written
        // file looks like after a crash.
        corpus.extend(
            (0..valid.len())
                .step_by(17)
                .map(|end| valid[..end].to_vec()),
        );
        // Deeper nesting than serde's recursion limit must fail, not overflow.
        let deep = format!(
            "{{\"version\":3,\"scenes\":{}{}{}",
            "[".repeat(2000),
            "]".repeat(2000),
            "}"
        );
        corpus.push(deep.into_bytes());

        let accepted = corpus.iter().filter(|bytes| assert_survives(bytes)).count();
        // The corpus has to reach the planning path at least once, otherwise
        // the test would only prove that garbage is rejected.
        assert!(accepted > 0, "no malformed document reached the plan");
    }

    #[test]
    fn randomly_mutated_documents_never_panic() {
        let valid = serde_json::to_vec(&serde_json::json!({
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 30.0, "sampleRate": 48000},
            "scenes": [{"id": 1, "name": "Root", "duration": 120}],
            "clips": [{
                "id": 1, "sceneId": 1, "type": "text", "start": 0, "duration": 60, "layer": 0,
                "effects": [{"id": "text", "params": {"text": "hello", "fontSize": 48}}]
            }]
        }))
        .expect("serialize the fixture");

        // A fixed linear-congruential generator: the corpus is different on
        // every iteration but identical between runs, so a failure is
        // reproducible.
        let mut accepted = 0usize;
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize
        };
        for _ in 0..300 {
            let mut bytes = valid.clone();
            match next() % 4 {
                0 => {
                    // Flip a byte: the common single-byte corruption.
                    let index = next() % bytes.len();
                    bytes[index] ^= (next() % 256) as u8;
                }
                1 => {
                    // Truncate, as an interrupted write would.
                    let end = next() % bytes.len();
                    bytes.truncate(end);
                }
                2 => {
                    // Delete a slice.
                    let start = next() % bytes.len();
                    let end = (start + 1 + next() % 8).min(bytes.len());
                    bytes.drain(start..end);
                }
                _ => {
                    // Insert junk.
                    let index = next() % bytes.len();
                    let junk = (next() % 4) as u8;
                    bytes.insert(index, [b'"', b'{', b'0', 0xff][junk as usize]);
                }
            }
            accepted += usize::from(assert_survives(&bytes));
        }
        // Single-byte damage often leaves a parseable document; the count is a
        // guard that the loop still exercises the normalisation path.
        assert!(
            accepted > 10,
            "only {accepted} mutated documents reached the plan"
        );
    }

    #[test]
    fn normalizes_versions_settings_scenes_and_clips() {
        let normalized = normalize(
            r#"{
                "version": 1,
                "settings": {"width": 0, "height": 50000, "fps": 0, "sampleRate": 500000},
                "scenes": [{"id": 4, "duration": -1, "lockedLayers": [-1, 2, 2, 200]}],
                "clips": [{"id": 8, "type": "camera", "layer": 500,
                    "audioPlugins": [{"id": ""}, {"id": "gain"}],
                    "effects": [{"id": "camera"}]}]
            }"#,
        );
        assert_eq!(normalized["version"], 1);
        assert_eq!(normalized["settings"]["width"], DEFAULT_WIDTH);
        assert_eq!(normalized["settings"]["height"], DEFAULT_HEIGHT);
        assert_eq!(normalized["settings"]["fps"], DEFAULT_FPS);
        assert_eq!(normalized["settings"]["sampleRate"], DEFAULT_SAMPLE_RATE);
        assert_eq!(normalized["scenes"][0]["duration"], DEFAULT_TOTAL_FRAMES);
        assert_eq!(normalized["scenes"][0]["gridBpm"], 120.0);
        assert_eq!(
            normalized["scenes"][0]["lockedLayers"],
            serde_json::json!([])
        );
        assert_eq!(normalized["clips"][0]["type"], "camera_control");
        assert_eq!(normalized["clips"][0]["layer"], 500);
        assert_eq!(
            normalized["clips"][0]["audioPlugins"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(normalized["clips"][0]["effects"][0]["id"], "camera_control");
    }

    #[test]
    fn audio_plugin_documents_drop_project_supplied_loader_identity() {
        let normalized = normalize(
            r#"{
                "version": 3,
                "clips": [{"id": 8, "type": "audio", "audioPlugins": [{
                    "id": "CLAP:fixture:0", "enabled": true, "params": {"0": 0.5},
                    "path": "/tmp/attacker.clap", "hostBackend": "carla",
                    "format": "CLAP", "nativeId": "fixture",
                    "carlaHostLibrary": "/tmp/attacker.so"
                }]}]
            }"#,
        );
        let plugin = &normalized["clips"][0]["audioPlugins"][0];
        assert_eq!(plugin["id"], "CLAP:fixture:0");
        for key in [
            "path",
            "hostBackend",
            "format",
            "nativeId",
            "carlaHostLibrary",
        ] {
            assert!(plugin.get(key).is_none(), "{key} must not round-trip");
        }
    }

    #[test]
    fn normalizes_frame_marks_by_sorting_deduplicating_and_bounding_notes() {
        let long_note = "x".repeat(MAX_MARK_NOTE_CHARS + 5);
        let input = format!(
            r#"{{
                "version": 3,
                "settings": {{}},
                "scenes": [{{
                    "id": 4,
                    "marks": [
                        {{"frame": 9, "note": "later", "markExtension": 1}},
                        {{"frame": -4, "note": "negative frames are dropped"}},
                        {{"frame": 3, "note": "earlier"}},
                        {{"frame": 9, "note": "duplicate keeps the first"}},
                        {{"frame": 4, "note": "{long_note}"}}
                    ]
                }}],
                "clips": []
            }}"#
        );
        let normalized = normalize(&input);
        let marks = normalized["scenes"][0]["marks"]
            .as_array()
            .expect("marks array");
        assert_eq!(marks.len(), 3);
        assert_eq!(marks[0]["frame"], 3);
        assert_eq!(marks[0]["note"], "earlier");
        assert_eq!(marks[1]["frame"], 4);
        assert_eq!(
            marks[1]["note"].as_str().expect("note").chars().count(),
            MAX_MARK_NOTE_CHARS
        );
        assert_eq!(marks[2]["frame"], 9);
        assert_eq!(marks[2]["note"], "later");
        // Extension fields on a mark survive normalization like every other document object.
        assert_eq!(marks[2]["markExtension"], 1);
    }

    #[test]
    fn a_document_without_marks_loads_with_an_empty_list() {
        let input = br#"{
            "version": 1,
            "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
            "scenes": [{"id": 0, "name": "Root"}],
            "clips": []
        }"#;
        let document = parse_project_document(input).expect("document without marks");
        assert!(document.scenes[0].marks.is_empty());
        let normalized = normalize(std::str::from_utf8(input).expect("utf-8 fixture"));
        assert_eq!(normalized["scenes"][0]["marks"], serde_json::json!([]));
        assert_eq!(
            normalized["scenes"][0]["layerSettings"],
            serde_json::json!([])
        );
    }

    #[test]
    fn normalizes_layer_settings_by_sorting_clamping_and_dropping_defaults() {
        let input = r##"{
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
            "scenes": [{
                "id": 1,
                "layerSettings": [
                    {"layer": 3, "name": "  Titles  ", "background": "#AABBCC",
                     "x": 12.5, "y": -4.0, "z": 0.0, "volumePercent": 50,
                     "layerExtension": "kept"},
                    {"layer": 1, "name": "", "background": "not-a-colour",
                     "x": 1.0, "y": 0.0, "z": 0.0, "volumePercent": 100},
                    {"layer": 3, "name": "duplicate layer is dropped"},
                    {"layer": -1, "name": "negative layers are dropped"},
                    {"layer": 700, "name": "beyond the timeline"},
                    {"layer": 5, "name": "", "x": 0.0, "y": 0.0,
                     "z": 0.0, "volumePercent": 100, "background": ""}
                ]
            }],
            "clips": []
        }"##;
        let normalized = normalize(input);
        let layers = normalized["scenes"][0]["layerSettings"]
            .as_array()
            .expect("layer settings array");
        // Layer 1 keeps its non-default x, layer 3 is first (so keeps its name),
        // layer 5 is entirely default and disappears.
        assert_eq!(layers.len(), 2);
        assert_eq!(layers[0]["layer"], 1);
        assert_eq!(layers[0]["background"], "", "an invalid colour is cleared");
        assert_eq!(layers[1]["layer"], 3);
        assert_eq!(layers[1]["name"], "Titles");
        assert_eq!(layers[1]["background"], "#aabbcc");
        assert_eq!(layers[1]["volumePercent"], 50.0);
        assert_eq!(layers[1]["layerExtension"], "kept");
    }

    #[test]
    fn clip_groups_are_normalized_and_invalid_ids_are_dropped() {
        let normalized = normalize(
            r#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [{"id": 1}],
                "clips": [
                    {"id": 1, "sceneId": 1, "type": "video", "group": 7},
                    {"id": 2, "sceneId": 1, "type": "video", "group": -2},
                    {"id": 3, "sceneId": 1, "type": "video", "group": "nope"},
                    {"id": 4, "sceneId": 1, "type": "video"}
                ]
            }"#,
        );
        assert_eq!(normalized["clips"][0]["group"], 7);
        assert!(normalized["clips"][1].get("group").is_none());
        assert!(normalized["clips"][2].get("group").is_none());
        assert!(normalized["clips"][3].get("group").is_none());
    }

    #[test]
    fn scene_labels_are_trimmed_bounded_and_default_to_empty() {
        let input = r#"{
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
            "scenes": [
                {"id": 1, "name": "Root", "label": "  B-roll\\day  "},
                {"id": 2, "name": "Other"}
            ],
            "clips": []
        }"#;
        let normalized = normalize(input);
        assert_eq!(normalized["scenes"][0]["label"], "B-roll\\day");
        assert_eq!(normalized["scenes"][1]["label"], "");
    }

    #[test]
    fn layer_settings_clamp_out_of_range_values() {
        let input = r#"{
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
            "scenes": [{
                "id": 1,
                "layerSettings": [
                    {"layer": 0, "x": 999999.0, "y": -999999.0, "z": 200000.0,
                     "volumePercent": 900},
                    {"layer": 2, "x": 1.0, "y": 2.0, "z": 3.0, "volumePercent": -20}
                ]
            }],
            "clips": []
        }"#;
        let normalized = normalize(input);
        let layers = normalized["scenes"][0]["layerSettings"]
            .as_array()
            .expect("layer settings array");
        assert_eq!(layers[0]["x"], MAX_LAYER_OFFSET);
        assert_eq!(layers[0]["y"], -MAX_LAYER_OFFSET);
        assert_eq!(layers[0]["z"], MAX_LAYER_OFFSET);
        assert_eq!(layers[0]["volumePercent"], MAX_LAYER_VOLUME_PERCENT);
        assert_eq!(layers[1]["volumePercent"], 0.0);
    }

    #[test]
    fn typed_document_preserves_extension_fields() {
        let input = r#"{
            "version": 3,
            "settings": {"width": 1920, "height": 1080, "fps": 60,
                "sampleRate": 48000, "settingsExtension": 1},
            "scenes": [{"id": 1, "name": "Scene", "sceneExtension": true}],
            "clips": [{"id": 2, "sceneId": 1, "type": "object", "start": 0,
                "duration": 10, "layer": 0, "clipExtension": "kept",
                "effects": [{"id": "object", "effectExtension": 7}]}],
            "documentExtension": {"owner": "plugin"}
        }"#;
        let document = parse_project_document(input.as_bytes()).expect("typed project document");
        assert_eq!(document.version, MAX_PROJECT_VERSION);
        assert_eq!(document.scenes[0].id, 1);
        assert_eq!(document.clips[0].scene_id, 1);
        assert_eq!(document.extra["documentExtension"]["owner"], "plugin");

        let normalized = normalize(input);
        assert_eq!(normalized["settings"]["settingsExtension"], 1);
        assert_eq!(normalized["scenes"][0]["sceneExtension"], true);
        assert_eq!(normalized["clips"][0]["clipExtension"], "kept");
        assert_eq!(normalized["clips"][0]["effects"][0]["effectExtension"], 7);
    }

    #[test]
    fn normalizes_legacy_playback_modes_without_changing_labels() {
        let normalized = normalize(
            r#"{
                "version": 3,
                "settings": {},
                "scenes": [{"id": 1}],
                "clips": [{"id": 2, "sceneId": 1, "type": "audio", "effects": [
                    {"id": "audio", "params": {"playMode": "時間直接指定"},
                     "keyframes": {"playMode": {"start": {"frame": 0, "value": "開始時間＋再生速度"},
                         "points": [{"frame": 10, "value": "時間直接指定"}]}}},
                    {"id": "video", "params": {"playMode": "Direct Frame"},
                     "keyframes": {"playMode": {"start": {"frame": 0, "value": "起始帧＋播放速度"},
                         "points": [{"frame": 10, "value": "直接指定帧"}]}}},
                    {"id": "label", "params": {"playMode": "時間直接指定"}}
                ]}]
            }"#,
        );
        assert_eq!(
            normalized["clips"][0]["effects"][0]["params"]["playMode"],
            "direct"
        );
        assert_eq!(
            normalized["clips"][0]["effects"][0]["keyframes"]["playMode"]["start"]["value"],
            "normal"
        );
        assert_eq!(
            normalized["clips"][0]["effects"][0]["keyframes"]["playMode"]["points"][0]["value"],
            "direct"
        );
        assert_eq!(
            normalized["clips"][0]["effects"][1]["params"]["playMode"],
            "direct"
        );
        assert_eq!(
            normalized["clips"][0]["effects"][1]["keyframes"]["playMode"]["start"]["value"],
            "normal"
        );
        assert_eq!(
            normalized["clips"][0]["effects"][1]["keyframes"]["playMode"]["points"][0]["value"],
            "direct"
        );
        assert_eq!(
            normalized["clips"][0]["effects"][2]["params"]["playMode"],
            "時間直接指定"
        );
    }

    #[test]
    fn rejects_invalid_roots_and_unsupported_versions() {
        assert_eq!(
            normalize_project_json(b"{broken"),
            Err(ProjectError::InvalidJson)
        );
        assert_eq!(
            normalize_project_json(b"[]"),
            Err(ProjectError::InvalidJson)
        );
        assert_eq!(
            normalize_project_json(br#"{"version": 4}"#),
            Err(ProjectError::UnsupportedVersion)
        );
    }
}
