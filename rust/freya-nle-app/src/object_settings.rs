use crate::effect_catalog::EffectCatalog;
use crate::status::StatusMessage;
use freya_nle_core::api::{
    AudioPluginDocument, ClipDocument, EffectDocument, EffectMetadata, ProjectDocument,
    evaluate_keyframe_track, inspect_keyframe_track,
};
pub use freya_nle_core::api::{KeyframePoint, keyframe_interpolation_names};
use serde_json::{Map, Value};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectControlKind {
    Number,
    Integer,
    Boolean,
    Text,
    Path,
    Color,
    Font,
    Choice,
    Header,
    Unsupported,
}

impl ObjectControlKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Number => "number",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::Text => "text",
            Self::Path => "path",
            Self::Color => "color",
            Self::Font => "font",
            Self::Choice => "choice",
            Self::Header => "header",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ObjectControlOption {
    pub value: Value,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ObjectControl {
    pub kind: ObjectControlKind,
    pub source_kind: String,
    pub param: Option<String>,
    pub label: String,
    pub minimum: Option<f64>,
    pub maximum: Option<f64>,
    pub step: Option<f64>,
    pub decimals: Option<usize>,
    pub unit: String,
    pub filter: String,
    pub disabled: bool,
    pub keyframed: bool,
    /// Reference expression stored on this parameter, when it has one.
    pub expression: Option<String>,
    /// A successful script track evaluation, distinct from the stored binding
    /// and the raw sample used for editing.
    pub script_readout: Option<f64>,
    pub value: Value,
    pub relative_frame: i32,
    pub clip_duration: i32,
    pub interval_start: i32,
    pub interval_end: i32,
    pub start_value: Value,
    pub end_value: Value,
    pub start_interpolation: String,
    pub keyframes: Vec<KeyframePoint>,
    pub options: Vec<ObjectControlOption>,
}

impl ObjectControl {
    pub fn display_value_at(&self, value: &Value) -> String {
        let value = value_payload(value);
        match value {
            Value::String(value) => value.clone(),
            Value::Number(number) => {
                if let Some(decimals) = self.decimals {
                    number
                        .as_f64()
                        .filter(|value| value.is_finite())
                        .map_or_else(|| number.to_string(), |value| format!("{value:.decimals$}"))
                } else {
                    number.to_string()
                }
            }
            Value::Bool(value) => value.to_string(),
            Value::Null => String::new(),
            value => value.to_string(),
        }
    }

    pub fn number_value_at(&self, value: &Value) -> f64 {
        value_payload(value)
            .as_f64()
            .filter(|value| value.is_finite())
            .unwrap_or_default()
    }

    pub fn bool_value_at(&self, value: &Value) -> bool {
        value_payload(value).as_bool().unwrap_or(false)
    }

    pub fn selected_option_at(&self, value: &Value) -> Option<usize> {
        let current = value_payload(value);
        self.options
            .iter()
            .position(|option| value_payload(&option.value) == current)
    }

    pub fn parse_text(&self, input: &str) -> Result<Value, StatusMessage> {
        match self.kind {
            ObjectControlKind::Integer => {
                let value = input.trim().parse::<i64>().map_err(|_| {
                    crate::status_message!(
                        "{} must be a whole number",
                        "{}必须为整数",
                        "{}には整数を入力してください",
                        self.label
                    )
                })?;
                let minimum = self.minimum.unwrap_or(i64::MIN as f64).ceil() as i64;
                let maximum = self.maximum.unwrap_or(i64::MAX as f64).floor() as i64;
                Ok(Value::from(if minimum <= maximum {
                    value.clamp(minimum, maximum)
                } else {
                    value
                }))
            }
            ObjectControlKind::Number => {
                let value = input
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite())
                    .ok_or_else(|| {
                        crate::status_message!(
                            "{} must be a number",
                            "{}必须为数值",
                            "{}には数値を入力してください",
                            self.label
                        )
                    })?;
                let minimum = self.minimum.unwrap_or(f64::MIN);
                let maximum = self.maximum.unwrap_or(f64::MAX);
                let value = if minimum <= maximum {
                    value.clamp(minimum, maximum)
                } else {
                    value
                };
                serde_json::Number::from_f64(value)
                    .map(Value::Number)
                    .ok_or_else(|| {
                        crate::status_message!(
                            "{} must be a number",
                            "{}必须为数值",
                            "{}には数値を入力してください",
                            self.label
                        )
                    })
            }
            ObjectControlKind::Text
            | ObjectControlKind::Path
            | ObjectControlKind::Color
            | ObjectControlKind::Font => Ok(Value::String(input.to_owned())),
            _ => Err(crate::status_message!(
                "{} cannot be edited as text",
                "{}不能作为文本编辑",
                "{}はテキストとして編集できません",
                self.label
            )),
        }
    }

    pub fn option_value(&self, index: usize) -> Option<Value> {
        self.options.get(index).map(|option| option.value.clone())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ObjectEffect {
    pub index: usize,
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub selected: bool,
    pub removable: bool,
    pub controls: Vec<ObjectControl>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioPluginSettings {
    pub index: usize,
    pub id: String,
    pub name: String,
    pub format: String,
    pub enabled: bool,
    pub selected: bool,
    pub controls: Vec<ObjectControl>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ObjectSettings {
    pub clip_id: i32,
    pub clip_label: String,
    pub audio_plugin_mode: bool,
    pub effects: Vec<ObjectEffect>,
    pub audio_plugins: Vec<AudioPluginSettings>,
}

pub fn project_object_settings(
    document: &ProjectDocument,
    clip: &ClipDocument,
    current_scene: i32,
    playhead: i32,
    catalog: &EffectCatalog,
    effect_is_selected: impl Fn(usize) -> bool,
) -> ObjectSettings {
    project_selection_settings(
        document,
        clip,
        current_scene,
        playhead,
        catalog,
        true,
        effect_is_selected,
    )
}

pub(crate) fn project_selection_settings(
    document: &ProjectDocument,
    clip: &ClipDocument,
    current_scene: i32,
    playhead: i32,
    catalog: &EffectCatalog,
    single_clip: bool,
    effect_is_selected: impl Fn(usize) -> bool,
) -> ObjectSettings {
    let relative_frame = playhead
        .saturating_sub(clip.start)
        .clamp(0, clip.duration.max(0));
    let audio_plugin_mode = clip.clip_type == "audio";
    let readouts = std::cell::LazyCell::new(|| {
        freya_nle_core::api::SceneRenderPlan::script_inspector_expressions(
            document,
            clip,
            relative_frame,
        )
    });
    let effects = clip
        .effects
        .iter()
        .enumerate()
        .map(|(index, effect)| {
            let metadata = catalog.find(&effect.id);
            ObjectEffect {
                index,
                id: effect.id.clone(),
                name: effect_name(effect, metadata),
                enabled: effect.enabled,
                selected: !audio_plugin_mode && effect_is_selected(index),
                removable: effect_is_removable(catalog, clip, index),
                controls: metadata.map_or_else(
                    || {
                        if is_running_script_effect(&effect.id) {
                            let mut rows = script_controls(effect, relative_frame, clip.duration);
                            for row in &mut rows {
                                // The primary clip's result cannot represent a selection,
                                // even when the raw values on all clips agree.
                                if single_clip
                                    && effect.enabled
                                    && row.expression.is_some()
                                    && row.kind == ObjectControlKind::Number
                                    && let Some(name) = &row.param
                                {
                                    row.script_readout = readouts
                                        .get(&index)
                                        .and_then(|values| values.get(name))
                                        .copied();
                                }
                            }
                            rows
                        } else {
                            placeholder_controls(effect)
                        }
                    },
                    |metadata| {
                        effect_controls(
                            metadata,
                            effect,
                            document,
                            current_scene,
                            relative_frame,
                            clip.duration,
                        )
                    },
                ),
            }
        })
        .collect();
    let audio_plugins = if audio_plugin_mode {
        clip.audio_plugins
            .iter()
            .enumerate()
            .map(|(index, plugin)| AudioPluginSettings {
                index,
                id: plugin.id.clone(),
                name: audio_plugin_name(plugin),
                format: plugin
                    .extra
                    .get("format")
                    .and_then(Value::as_str)
                    .filter(|format| !format.is_empty())
                    .or_else(|| {
                        plugin
                            .id
                            .split(':')
                            .next()
                            .filter(|format| !format.is_empty())
                    })
                    .unwrap_or_default()
                    .to_owned(),
                enabled: plugin.enabled,
                selected: effect_is_selected(index),
                controls: audio_plugin_controls(plugin, relative_frame, clip.duration),
            })
            .collect()
    } else {
        Vec::new()
    };
    let clip_label = catalog
        .find(&clip.clip_type)
        .map(|metadata| metadata.name.clone())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| clip.clip_type.clone());
    ObjectSettings {
        clip_id: clip.id,
        clip_label,
        audio_plugin_mode,
        effects,
        audio_plugins,
    }
}

pub(crate) fn replace_value_payload(original: &Value, value: Value) -> Value {
    if let Some(mut object) = original
        .as_object()
        .filter(|object| object.contains_key("$aviqtlType"))
        .cloned()
    {
        let value = match object.get("$aviqtlType").and_then(Value::as_str) {
            Some("int" | "integer") => value
                .as_f64()
                .filter(|value| value.is_finite())
                .map(|value| {
                    Value::from(value.round().clamp(i64::MIN as f64, i64::MAX as f64) as i64)
                })
                .unwrap_or(value),
            _ => value,
        };
        object.insert("value".to_owned(), value);
        Value::Object(object)
    } else {
        value
    }
}

struct ControlSamples {
    value: Value,
    keyframes: Vec<KeyframePoint>,
    interval_start: i32,
    interval_end: i32,
    start_value: Value,
    end_value: Value,
    start_interpolation: String,
}

fn control_samples(
    track: Option<&Value>,
    fallback: &Value,
    frame: i32,
    duration: i32,
) -> ControlSamples {
    let duration = duration.max(0);
    let sample = |at| evaluate_keyframe_track(track, fallback, duration, at);
    let keyframes = inspect_keyframe_track(track, fallback, duration);
    let (interval_start, interval_end) = keyframe_interval(&keyframes, frame, duration);
    let start_interpolation = if track.is_some() {
        keyframes
            .iter()
            .find(|point| point.frame == interval_start)
            .map_or_else(|| "linear".to_owned(), |point| point.interpolation.clone())
    } else {
        "constant".to_owned()
    };
    ControlSamples {
        value: sample(frame),
        keyframes,
        interval_start,
        interval_end,
        start_value: sample(interval_start),
        end_value: sample(interval_end),
        start_interpolation,
    }
}

fn control_expression(effect: &EffectDocument, name: &str) -> Option<String> {
    effect
        .extra
        .get("expressions")?
        .get(name)?
        .as_str()
        .map(str::to_owned)
}

/// Editable controls for a running ExEdit script effect: one Number row per trackbar
/// and one Boolean row per checkbox, labelled and ranged from the script's declared
/// parameter model. The flat `track0`/`check0` parameters are what the standard editor
/// writes, so edits, undo, and keyframes work through the ordinary machinery.
fn script_controls(
    effect: &EffectDocument,
    relative_frame: i32,
    clip_duration: i32,
) -> Vec<ObjectControl> {
    let descriptions = script_param_descriptions(effect);
    let duration = clip_duration.max(0);
    let frame = relative_frame.clamp(0, duration);
    let mut controls = Vec::new();
    // Import and project loading materialize valid controls. Raw EXO fields
    // without a typed parameter cannot be edited through the workspace.
    for prefix in ["track", "check"] {
        let is_check = prefix == "check";
        for (key, fallback) in effect
            .params
            .iter()
            .filter(|(name, _)| name.starts_with(prefix))
        {
            let track = effect.keyframes.as_ref().and_then(|tracks| tracks.get(key));
            let ControlSamples {
                value,
                keyframes,
                interval_start,
                interval_end,
                start_value,
                end_value,
                start_interpolation,
            } = control_samples(track, fallback, frame, duration);
            let description = descriptions.get(key.as_str()).copied();
            let label = description
                .and_then(|description| description.get("label"))
                .and_then(Value::as_str)
                .filter(|label| !label.is_empty())
                .unwrap_or(key);
            let mut control = ObjectControl {
                kind: if is_check {
                    ObjectControlKind::Boolean
                } else {
                    ObjectControlKind::Number
                },
                source_kind: "script".to_owned(),
                param: Some(key.clone()),
                label: label.to_owned(),
                expression: control_expression(effect, key),
                script_readout: None,
                minimum: description
                    .and_then(|d| d.get("min"))
                    .and_then(Value::as_f64),
                maximum: description
                    .and_then(|d| d.get("max"))
                    .and_then(Value::as_f64),
                step: description
                    .and_then(|d| d.get("step"))
                    .and_then(Value::as_f64),
                decimals: Some(3),
                unit: description
                    .and_then(|d| d.get("unit"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        description
                            .and_then(|d| d.get("scale"))
                            .and_then(Value::as_f64)
                            .map(|scale| format!("×{scale}"))
                    })
                    .unwrap_or_default(),
                filter: String::new(),
                disabled: false,
                keyframed: track.is_some(),
                value,
                relative_frame,
                clip_duration: duration,
                interval_start,
                interval_end,
                start_value,
                end_value,
                start_interpolation,
                keyframes,
                options: Vec::new(),
            };
            if is_check {
                control.minimum = None;
                control.maximum = None;
                control.step = None;
                control.decimals = None;
            }
            controls.push(control);
        }
    }
    controls
}

/// Builds read-only controls for an imported placeholder.
///
/// A placeholder has no catalogue entry, so without this the object settings panel shows an
/// empty effect with no hint of what AviUtl had configured. Listing the keys the importer
/// preserved makes the object inspectable, and marking them unsupported keeps the UI from
/// pretending they can be edited here.
fn placeholder_controls(effect: &EffectDocument) -> Vec<ObjectControl> {
    let label = effect
        .params
        .get("exoDisplayName")
        .and_then(Value::as_str)
        .unwrap_or(&effect.name)
        .to_owned();
    let mut controls = vec![unsupported_control(
        "exoDisplayName",
        &label,
        Value::from(label.clone()),
    )];
    for (key, label) in [("exoScript", "Script"), ("exoScriptParameter", "param")] {
        if let Some(value) = effect.params.get(key) {
            controls.push(unsupported_control(key, label, value.clone()));
        }
    }
    for (key, value) in &effect.params {
        let Some(name) = key.strip_prefix("exo_") else {
            continue;
        };
        if name.starts_with("exo")
            || [("name", "exoScript"), ("param", "exoScriptParameter")]
                .into_iter()
                .any(|(raw, stored)| name == raw && effect.params.get(stored) == Some(value))
            || effect
                .params
                .get("exoChecks")
                .and_then(|checks| checks.get(name))
                == Some(value)
        {
            continue;
        }
        controls.push(unsupported_control(key, name, value.clone()));
    }
    // The importer keeps an object's trackbars and checkboxes nested, because `track0` and
    // `check0` are lists rather than parameters of their own. Reading only the top-level
    // `exo_` keys meant a preserved script object showed none of its numbers, which are the
    // settings it actually has.
    //
    // When the script catalog resolved the entry, each trackbar row shows the label the
    // script gave it with its range and unit instead of the bare key: `E序号` rather than
    // `track0`. The value comes from `exoTracks`, which is what this object had the
    // control set to.
    let descriptions = script_param_descriptions(effect);
    for group in ["exoTracks", "exoChecks", "aup2Items"] {
        let Some(entries) = effect.params.get(group).and_then(Value::as_object) else {
            continue;
        };
        for (key, value) in entries {
            let description = descriptions.get(key.as_str()).copied();
            let label = description
                .and_then(|description| description.get("label"))
                .and_then(Value::as_str)
                .filter(|label| !label.is_empty())
                .unwrap_or(key);
            let mut control = unsupported_control(key, label, value.clone());
            if let Some(description) = description {
                control.minimum = description.get("min").and_then(Value::as_f64);
                control.maximum = description.get("max").and_then(Value::as_f64);
                control.step = description.get("step").and_then(Value::as_f64);
                control.unit = description
                    .get("unit")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        description
                            .get("scale")
                            .and_then(Value::as_f64)
                            .map(|scale| format!("×{scale}"))
                    })
                    .unwrap_or_default();
            }
            controls.push(control);
        }
    }
    controls
}

/// Whether an effect id names a running ExEdit script, whose controls are editable.
fn is_running_script_effect(id: &str) -> bool {
    id == "aviutl_script" || id == "aviutl_anm_script"
}

/// Borrow the original metadata; a malformed description must not hide valid later rows.
fn script_param_descriptions(
    effect: &EffectDocument,
) -> std::collections::BTreeMap<&str, &Map<String, Value>> {
    let mut map = std::collections::BTreeMap::new();
    for description in effect
        .params
        .get("exoScriptParams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(object) = description.as_object()
            && let Some(name) = object.get("name").and_then(Value::as_str)
        {
            map.entry(name).or_insert(object);
        }
    }
    map
}

/// One read-only row for a preserved value.
fn unsupported_control(param: &str, label: &str, value: Value) -> ObjectControl {
    ObjectControl {
        kind: ObjectControlKind::Unsupported,
        source_kind: "unsupported".to_owned(),
        param: Some(param.to_owned()),
        label: label.to_owned(),
        expression: None,
        script_readout: None,
        minimum: None,
        maximum: None,
        step: None,
        decimals: None,
        unit: String::new(),
        filter: String::new(),
        disabled: true,
        keyframed: false,
        value: value.clone(),
        relative_frame: 0,
        clip_duration: 0,
        interval_start: 0,
        interval_end: 0,
        start_value: value.clone(),
        end_value: value,
        start_interpolation: String::new(),
        keyframes: Vec::new(),
        options: Vec::new(),
    }
}

fn effect_controls(
    metadata: &EffectMetadata,
    effect: &EffectDocument,
    document: &ProjectDocument,
    current_scene: i32,
    relative_frame: i32,
    clip_duration: i32,
) -> Vec<ObjectControl> {
    metadata
        .ui
        .get("controls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| {
            let definition = value.as_object()?;
            let source_kind = definition.get("type")?.as_str()?.to_owned();
            let kind = control_kind(&source_kind);
            let param = definition
                .get("param")
                .or_else(|| definition.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let label = definition
                .get("label")
                .and_then(Value::as_str)
                .or(param.as_deref())
                .unwrap_or("パラメータ")
                .to_owned();
            let fallback = param
                .as_deref()
                .and_then(|name| {
                    effect
                        .params
                        .get(name)
                        .or_else(|| metadata.params.get(name))
                })
                .cloned()
                .unwrap_or(Value::Null);
            let expression = param
                .as_deref()
                .and_then(|name| control_expression(effect, name));
            let track = param
                .as_deref()
                .and_then(|name| effect.keyframes.as_ref()?.get(name));
            let ControlSamples {
                value,
                keyframes,
                interval_start,
                interval_end,
                start_value,
                end_value,
                start_interpolation,
            } = control_samples(track, &fallback, relative_frame, clip_duration);
            let source_property = definition
                .get("sourceProperty")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let exclude_current_scene = definition
                .get("excludeCurrentScene")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let options = if source_kind == "combo" && source_property == "scenes" {
                document
                    .scenes
                    .iter()
                    .filter(|scene| !exclude_current_scene || scene.id != current_scene)
                    .map(|scene| ObjectControlOption {
                        value: Value::from(scene.id),
                        label: scene.name.clone(),
                    })
                    .collect()
            } else {
                definition
                    .get("options")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(control_option)
                    .collect()
            };
            Some(ObjectControl {
                kind,
                source_kind,
                param,
                label,
                minimum: definition.get("min").and_then(Value::as_f64),
                maximum: definition.get("max").and_then(Value::as_f64),
                step: definition.get("step").and_then(Value::as_f64),
                decimals: definition
                    .get("decimals")
                    .and_then(Value::as_u64)
                    .and_then(|value| usize::try_from(value).ok()),
                unit: definition
                    .get("unit")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                filter: control_filter(definition.get("filter")),
                disabled: definition
                    .get("disabledByVideoLink")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    && effect_source_is_video(effect)
                    && effect.params.get("linkedVideo").and_then(Value::as_bool) == Some(true),
                keyframed: track.is_some(),
                expression: expression.clone(),
                script_readout: None,
                value,
                relative_frame,
                clip_duration: clip_duration.max(0),
                interval_start,
                interval_end,
                start_value,
                end_value,
                start_interpolation,
                keyframes,
                options,
            })
        })
        .collect()
}

fn audio_plugin_controls(
    plugin: &AudioPluginDocument,
    relative_frame: i32,
    clip_duration: i32,
) -> Vec<ObjectControl> {
    plugin
        .extra
        .get("parameterInfo")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| {
            let definition = value.as_object()?;
            if definition
                .get("hidden")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return None;
            }
            let index = definition.get("index")?.as_u64()?;
            let param = index.to_string();
            let minimum = definition
                .get("minimum")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .unwrap_or(0.0);
            let maximum = definition
                .get("maximum")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .filter(|value| *value >= minimum)
                .unwrap_or(1.0_f64.max(minimum));
            let fallback = plugin
                .params
                .get(&param)
                .cloned()
                .or_else(|| definition.get("default").cloned())
                .unwrap_or_else(|| Value::from(minimum));
            let track = plugin
                .keyframes
                .as_ref()
                .and_then(|tracks| tracks.get(&param));
            let duration = clip_duration.max(0);
            let frame = relative_frame.clamp(0, duration);
            let value = evaluate_keyframe_track(track, &fallback, duration, frame);
            let keyframes = inspect_keyframe_track(track, &fallback, duration);
            let (interval_start, interval_end) = keyframe_interval(&keyframes, frame, duration);
            let start_value = evaluate_keyframe_track(track, &fallback, duration, interval_start);
            let end_value = evaluate_keyframe_track(track, &fallback, duration, interval_end);
            let start_interpolation = if track.is_some() {
                keyframes
                    .iter()
                    .find(|point| point.frame == interval_start)
                    .map_or_else(|| "linear".to_owned(), |point| point.interpolation.clone())
            } else {
                "constant".to_owned()
            };
            let step_count = definition
                .get("stepCount")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or_default();
            let step = (step_count > 1).then(|| {
                let step = (maximum - minimum) / f64::from(step_count - 1);
                if step.is_finite() && step > 0.0 {
                    step
                } else {
                    0.001
                }
            });
            Some(ObjectControl {
                kind: ObjectControlKind::Number,
                source_kind: "slider".to_owned(),
                param: Some(param),
                label: definition
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .map_or_else(|| index.to_string(), str::to_owned),
                minimum: Some(minimum),
                maximum: Some(maximum),
                step,
                decimals: Some(3),
                unit: definition
                    .get("unit")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                filter: String::new(),
                disabled: definition
                    .get("readOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                keyframed: track.is_some(),
                expression: None,
                script_readout: None,
                value,
                relative_frame: frame,
                clip_duration: duration,
                interval_start,
                interval_end,
                start_value,
                end_value,
                start_interpolation,
                keyframes,
                options: Vec::new(),
            })
        })
        .collect()
}

fn audio_plugin_name(plugin: &AudioPluginDocument) -> String {
    plugin
        .extra
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(&plugin.id)
        .to_owned()
}

fn keyframe_interval(points: &[KeyframePoint], current_frame: i32, duration: i32) -> (i32, i32) {
    let duration = duration.max(0);
    if points.is_empty() {
        return (0, duration);
    }
    if current_frame >= duration {
        let start = points
            .iter()
            .rev()
            .find(|point| point.frame < duration)
            .map_or(0, |point| point.frame);
        return (start, duration);
    }
    let Some((index, start)) = points
        .iter()
        .enumerate()
        .rev()
        .find(|(_, point)| point.frame <= current_frame)
    else {
        return (0, points[0].frame.min(duration));
    };
    let end = points
        .get(index + 1)
        .map_or(duration, |point| point.frame.min(duration));
    (start.frame, end)
}

fn control_kind(kind: &str) -> ObjectControlKind {
    match kind {
        "float" | "number" | "slider" | "spinner" => ObjectControlKind::Number,
        "int" | "integer" | "scene_id" => ObjectControlKind::Integer,
        "bool" | "boolean" => ObjectControlKind::Boolean,
        "string" | "text" => ObjectControlKind::Text,
        "path" | "file" => ObjectControlKind::Path,
        "color" | "colour" => ObjectControlKind::Color,
        "font" => ObjectControlKind::Font,
        "enum" | "combo" => ObjectControlKind::Choice,
        "header" => ObjectControlKind::Header,
        _ => ObjectControlKind::Unsupported,
    }
}

fn control_filter(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if let Some(filter) = value.as_str() {
        return filter.to_owned();
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(";;")
}

fn control_option(value: &Value) -> Option<ObjectControlOption> {
    if let Some(label) = value.as_str() {
        return Some(ObjectControlOption {
            value: Value::String(label.to_owned()),
            label: label.to_owned(),
        });
    }
    let object = value.as_object()?;
    let option_value = object
        .get("value")
        .or_else(|| object.get("id"))
        .or_else(|| object.get("label"))?
        .clone();
    let label = object
        .get("label")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| value_payload(&option_value).to_string());
    Some(ObjectControlOption {
        value: option_value,
        label,
    })
}

fn effect_name(effect: &EffectDocument, metadata: Option<&EffectMetadata>) -> String {
    if !effect.name.is_empty() {
        effect.name.clone()
    } else if let Some(name) = metadata
        .map(|metadata| metadata.name.as_str())
        .filter(|name| !name.is_empty())
    {
        name.to_owned()
    } else {
        effect.id.clone()
    }
}

fn effect_is_removable(catalog: &EffectCatalog, clip: &ClipDocument, effect_index: usize) -> bool {
    clip.effects.get(effect_index).is_some_and(|effect| {
        catalog
            .find(&effect.id)
            .map(|metadata| metadata.kind == "effect")
            .unwrap_or_else(|| {
                !((effect_index == 0 && effect.id == "transform") || effect.id == clip.clip_type)
            })
    })
}

fn effect_source_is_video(effect: &EffectDocument) -> bool {
    effect
        .params
        .get("source")
        .map(value_payload)
        .and_then(Value::as_str)
        .and_then(|source| Path::new(source).extension())
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["mp4", "mov", "avi", "mkv", "webm", "wmv"]
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

pub(crate) fn value_payload(value: &Value) -> &Value {
    value
        .as_object()
        .filter(|object| object.contains_key("$aviqtlType"))
        .and_then(|object| object.get("value"))
        .unwrap_or(value)
}

#[cfg(test)]
mod placeholder_tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn running_script_controls_are_editable_with_labels_and_ranges() {
        let effect = EffectDocument {
            id: "aviutl_script".to_owned(),
            name: "自定义物件".to_owned(),
            enabled: true,
            params: serde_json::Map::from_iter([
                (
                    "exoTracks".to_owned(),
                    json!({"track0": "15", "track1": "3"}),
                ),
                ("exoChecks".to_owned(), json!({"check0": "1"})),
                // The importer writes the flat, typed values beside the raw maps.
                ("track0".to_owned(), json!(15.0)),
                ("track1".to_owned(), json!(3.0)),
                ("check0".to_owned(), json!(true)),
                (
                    "exoScriptParams".to_owned(),
                    json!([
                        {"name": "track0", "label": "半径", "min": 0.0, "max": 100.0, "step": 1.0, "default": 20.0},
                        {"name": "track1", "label": "速度", "min": -10.0, "max": 10.0, "step": 0.1, "default": 0.0},
                        {"name": "check0", "label": "结合", "kind": "check", "default": false}
                    ]),
                ),
                ("scriptBody".to_owned(), json!("obj.ox = obj.track0")),
            ]),
            keyframes: None,
            extra: BTreeMap::new(),
        };
        let controls = script_controls(&effect, 0, 30);
        assert_eq!(controls.len(), 3);
        let track = &controls[0];
        assert_eq!(track.kind, ObjectControlKind::Number);
        assert_eq!(track.param.as_deref(), Some("track0"));
        assert_eq!(track.label, "半径");
        assert_eq!(track.minimum, Some(0.0));
        assert_eq!(track.maximum, Some(100.0));
        assert!(!track.disabled, "a running script's rows are editable");
        assert_eq!(track.value, json!(15.0));
        let check = &controls[2];
        assert_eq!(check.kind, ObjectControlKind::Boolean);
        assert_eq!(check.param.as_deref(), Some("check0"));
        assert_eq!(check.value, json!(true));

        let mut defaults = effect.clone();
        for key in ["exoScriptParams", "exoTracks", "exoChecks"] {
            defaults.params.remove(key);
        }
        defaults.keyframes = Some(
            serde_json::from_value(
                json!({"track0":{"start":{"frame":0,"value":15.0,"interp":"linear"},
                    "points":[{"frame":29,"value":73.0}
                ]}}),
            )
            .unwrap(),
        );
        let rows = script_controls(&defaults, 5, 30);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].value, true);
        let row = &rows[0];
        assert_eq!(row.label, "track0");
        assert_eq!((row.interval_start, row.interval_end), (0, 29));
        assert_eq!(row.value, 25.0);
        assert_eq!(row.start_value, 15.0);
        assert_eq!(row.end_value, 73.0);
        assert_eq!(row.start_interpolation, "linear");
        assert!(row.keyframes.iter().any(|point| point.frame == 29));

        // The dispatch picks these for a running script id and the placeholder rows
        // for everything else.
        assert!(is_running_script_effect("aviutl_script"));
        assert!(is_running_script_effect("aviutl_anm_script"));
        assert!(!is_running_script_effect("aviutl.exo.placeholder"));
    }

    #[test]
    fn placeholders_expose_their_preserved_values() {
        let effect = EffectDocument {
            id: "aviutl.exo.placeholder".to_owned(),
            name: "自定义物件".to_owned(),
            enabled: false,
            params: serde_json::Map::from_iter([
                ("exoDisplayName".to_owned(), json!("自定义物件")),
                ("exoScript".to_owned(), json!("uf_easing")),
                // What `placeholder_effect` actually writes: the trackbars are nested.
                (
                    "exoTracks".to_owned(),
                    json!({"track0": "25.00", "track1": "3.00"}),
                ),
                ("exoChecks".to_owned(), json!({"check0": "100"})),
                ("exo_color".to_owned(), json!("ffffff")),
            ]),
            keyframes: None,
            extra: BTreeMap::new(),
        };
        let controls = placeholder_controls(&effect);
        let labels: Vec<&str> = controls.iter().map(|row| row.label.as_str()).collect();
        assert!(labels.contains(&"自定义物件"));
        assert!(labels.contains(&"Script"));
        assert!(labels.contains(&"track0"), "a preserved trackbar is shown");
        assert!(labels.contains(&"track1"));
        assert!(labels.contains(&"check0"));
        assert!(labels.contains(&"color"));
        assert!(controls.iter().all(|row| row.disabled));
        assert!(
            controls
                .iter()
                .all(|row| row.kind == ObjectControlKind::Unsupported),
            "a placeholder must not look editable"
        );
    }

    #[test]
    fn aup2_placeholders_expose_their_preserved_items() {
        let effect = EffectDocument {
            id: "aviutl.exo.placeholder".to_owned(),
            name: "クロマキー".to_owned(),
            enabled: false,
            params: serde_json::Map::from_iter([
                ("exoDisplayName".to_owned(), json!("クロマキー")),
                (
                    "aup2Items".to_owned(),
                    json!({
                        "基準色": "",
                        "境界補正": "1",
                        "彩度範囲": "96"
                    }),
                ),
                (
                    "aup2Reason".to_owned(),
                    json!("クロマキー: no Freya NLE effect mapping"),
                ),
            ]),
            keyframes: None,
            extra: BTreeMap::new(),
        };
        let controls = placeholder_controls(&effect);
        let labels: Vec<&str> = controls.iter().map(|row| row.label.as_str()).collect();
        assert!(labels.contains(&"クロマキー"));
        assert!(labels.contains(&"基準色"));
        assert!(labels.contains(&"境界補正"));
        assert!(labels.contains(&"彩度範囲"));
        let saturation = controls
            .iter()
            .find(|row| row.label == "彩度範囲")
            .expect("AviUtl2 item row is present");
        assert_eq!(saturation.value, json!("96"));
        assert!(controls.iter().all(|row| row.disabled));
        assert!(
            controls
                .iter()
                .all(|row| row.kind == ObjectControlKind::Unsupported),
            "preserved AviUtl2 items must stay read-only"
        );
    }

    #[test]
    fn resolved_script_parameters_label_their_rows() {
        // What `placeholder_effect` writes when the script catalog resolved the entry: the
        // entry's parameter model under `exoScriptParams`, alongside the raw values.
        let effect = EffectDocument {
            id: "aviutl.exo.placeholder".to_owned(),
            name: "自定义物件".to_owned(),
            enabled: false,
            params: serde_json::Map::from_iter([
                ("exoDisplayName".to_owned(), json!("自定义物件")),
                (
                    "exoTracks".to_owned(),
                    json!({"track0": "25.00", "track1": "3.00"}),
                ),
                (
                    "exoScriptParams".to_owned(),
                    json!([
                        {"label": "Malformed description"},
                        {
                            "name": "track0",
                            "label": "E序号",
                            "min": 1.0,
                            "max": 99999999.0,
                            "default": 1.0,
                            "step": 1.0,
                        },
                        {
                            "name": "track1",
                            "label": "连接点",
                            "min": -99.0,
                            "max": 99.0,
                            "default": 0.0,
                            "step": 0.01,
                        },
                        {
                            "name": "check0",
                            "label": "结合",
                            "kind": "check",
                            "default": false,
                        },
                    ]),
                ),
            ]),
            keyframes: None,
            extra: BTreeMap::new(),
        };
        let controls = placeholder_controls(&effect);
        let track0 = controls
            .iter()
            .find(|row| row.param.as_deref() == Some("track0"))
            .expect("the trackbar row is present");
        // The row carries the script's label and range rather than the bare key.
        assert_eq!(track0.label, "E序号");
        assert_eq!(track0.minimum, Some(1.0));
        assert_eq!(track0.maximum, Some(99_999_999.0));
        assert_eq!(track0.step, Some(1.0));
        assert_eq!(track0.value, json!("25.00"));
        let track1 = controls
            .iter()
            .find(|row| row.param.as_deref() == Some("track1"))
            .unwrap();
        assert_eq!(track1.label, "连接点");
        assert_eq!(track1.step, Some(0.01));
        // A row the descriptions do not cover keeps the bare key as its label.
        let other = placeholder_controls(&EffectDocument {
            id: "aviutl.exo.placeholder".to_owned(),
            name: String::new(),
            enabled: false,
            params: serde_json::Map::from_iter([(
                "exoTracks".to_owned(),
                json!({"track9": "1.00"}),
            )]),
            keyframes: None,
            extra: BTreeMap::new(),
        });
        // The first row is always the display name; the trackbar rows follow.
        assert_eq!(other[0].label, "");
        let track9 = other
            .iter()
            .find(|row| row.param.as_deref() == Some("track9"))
            .expect("the trackbar row is present");
        assert_eq!(track9.label, "track9");
        assert_eq!(track9.minimum, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freya_nle_core::api::{TimelineState, parse_effect_metadata};
    use serde_json::json;

    #[test]
    fn controls_preserve_metadata_order_types_options_and_ranges() {
        let metadata =
            parse_effect_metadata(include_bytes!("../../../catalog/effects/transform.json"))
                .expect("transform metadata");
        let effect = EffectDocument {
            id: "transform".to_owned(),
            name: String::new(),
            enabled: true,
            params: metadata.params.clone(),
            keyframes: None,
            extra: Default::default(),
        };
        let document = TimelineState::from_json(
            br#"{"version":3,"scenes":[{"id":1,"name":"Root","duration":300}],"clips":[]}"#,
        )
        .expect("document")
        .snapshot();
        let controls = effect_controls(&metadata, &effect, &document, 1, 0, 100);

        assert_eq!(
            controls
                .first()
                .and_then(|control| control.param.as_deref()),
            Some("x")
        );
        assert_eq!(
            controls.last().and_then(|control| control.param.as_deref()),
            Some("backfaceVisible")
        );
        let blend = controls
            .iter()
            .find(|control| control.param.as_deref() == Some("blendMode"))
            .expect("blend mode");
        assert_eq!(blend.kind, ObjectControlKind::Choice);
        assert_eq!(blend.options[0].label, "通常");
        assert_eq!(blend.options[0].value, json!("通常"));
    }

    #[test]
    fn a_reference_expression_is_exposed_on_its_control() {
        let metadata =
            parse_effect_metadata(include_bytes!("../../../catalog/effects/transform.json"))
                .expect("transform metadata");
        let mut extra = std::collections::BTreeMap::new();
        extra.insert("expressions".to_owned(), json!({"x": "10 * 2"}));
        let effect = EffectDocument {
            id: "transform".to_owned(),
            name: String::new(),
            enabled: true,
            params: metadata.params.clone(),
            keyframes: None,
            extra,
        };
        let document = TimelineState::from_json(
            br#"{"version":3,"scenes":[{"id":1,"name":"Root","duration":300}],"clips":[]}"#,
        )
        .expect("document")
        .snapshot();
        let controls = effect_controls(&metadata, &effect, &document, 1, 0, 100);
        let x = controls
            .iter()
            .find(|control| control.param.as_deref() == Some("x"))
            .expect("x control");
        assert_eq!(x.expression.as_deref(), Some("10 * 2"));
        assert!(
            controls
                .iter()
                .filter(|control| control.param.as_deref() != Some("x"))
                .all(|control| control.expression.is_none())
        );
    }

    #[test]
    fn path_filters_preserve_qt_string_and_array_metadata() {
        assert_eq!(control_filter(None), "");
        assert_eq!(
            control_filter(Some(&json!("Images (*.png *.jpg)"))),
            "Images (*.png *.jpg)"
        );
        assert_eq!(
            control_filter(Some(&json!([
                "Images (*.png *.jpg)",
                "Video (*.mp4 *.mov)",
                42
            ]))),
            "Images (*.png *.jpg);;Video (*.mp4 *.mov)"
        );
    }

    #[test]
    fn scene_combo_is_resolved_from_the_live_document() {
        let metadata =
            parse_effect_metadata(include_bytes!("../../../catalog/objects/SceneObject.json"))
                .expect("scene metadata");
        let effect = EffectDocument {
            id: "scene".to_owned(),
            name: String::new(),
            enabled: true,
            params: metadata.params.clone(),
            keyframes: None,
            extra: Default::default(),
        };
        let document = TimelineState::from_json(
            br#"{"version":3,"scenes":[{"id":1,"name":"Root","duration":300},{"id":2,"name":"Nested","duration":120}],"clips":[]}"#,
        )
        .expect("document")
        .snapshot();
        let controls = effect_controls(&metadata, &effect, &document, 1, 0, 100);
        let scene = controls
            .iter()
            .find(|control| control.param.as_deref() == Some("targetSceneId"))
            .expect("scene combo");

        assert_eq!(scene.options.len(), 1);
        assert_eq!(scene.options[0].label, "Nested");
        assert_eq!(scene.options[0].value, json!(2));
    }

    #[test]
    fn text_parsing_and_payload_replacement_keep_qt_value_contracts() {
        let integer = ObjectControl {
            kind: ObjectControlKind::Integer,
            source_kind: "int".to_owned(),
            param: Some("quality".to_owned()),
            label: "Quality".to_owned(),
            minimum: Some(0.0),
            maximum: Some(10.0),
            step: Some(1.0),
            decimals: Some(0),
            unit: String::new(),
            filter: String::new(),
            disabled: false,
            keyframed: false,
            expression: None,
            script_readout: None,
            value: json!(0),
            relative_frame: 0,
            clip_duration: 100,
            interval_start: 0,
            interval_end: 100,
            start_value: json!(0),
            end_value: json!(0),
            start_interpolation: "constant".to_owned(),
            keyframes: Vec::new(),
            options: Vec::new(),
        };
        assert_eq!(integer.parse_text("12").expect("integer"), json!(10));
        assert!(integer.parse_text("4.6").is_err());
        let mut text = integer.clone();
        text.kind = ObjectControlKind::Text;
        assert_eq!(
            text.parse_text("  keep me  ").expect("text"),
            json!("  keep me  ")
        );

        let original = json!({"$aviqtlType":"int","value":0,"extension":7});
        let edited = replace_value_payload(&original, json!(4.6));
        assert_eq!(edited["$aviqtlType"], "int");
        assert_eq!(edited["value"], 5);
        assert_eq!(edited["extension"], 7);
    }

    #[test]
    fn only_enabled_script_controls_spend_the_inspector_budget() {
        let expression = format!("value * 2{}", " ".repeat(9990));
        let effects: Vec<_> = (0..20)
            .map(|index| {
                json!({
                    "id":"aviutl_anm_script", "enabled":index >= 9,
                    "params":{"track0":12}, "expressions":{"track0":expression}
                })
            })
            .collect();
        let state = TimelineState::from_json(&serde_json::to_vec(&json!({
            "version":3, "scenes":[{"id":1,"duration":300}],
            "clips":[{"id":7,"sceneId":1,"type":"rect","start":10,"duration":100,"effects":effects}]
        })).unwrap()).unwrap();
        let document = state.snapshot();
        let (catalog, _) = EffectCatalog::load();
        // The selected object is outside the playhead. Disabled effects must
        // not starve the first enabled one; later ones can still hit the cap.
        let settings =
            project_object_settings(&document, &document.clips[0], 1, 0, &catalog, |_| false);
        assert_eq!(settings.effects[9].controls[0].script_readout, Some(24.0));
        for i in [0, 19] {
            let row = &settings.effects[i].controls[0];
            assert!(row.expression.is_some());
            assert_eq!(row.script_readout, None);
            assert_eq!(row.value, 12);
            assert_eq!(row.start_value, 12);
            assert_eq!(row.end_value, 12);
        }
    }

    #[test]
    fn projection_uses_current_keyframe_values_and_removable_metadata() {
        let state = TimelineState::from_json(
            br#"{
                "version":3,
                "scenes":[{"id":1,"name":"Root","duration":300}],
                "clips":[{
                    "id":7,"sceneId":1,"type":"rect","start":10,"duration":100,"layer":0,
                    "effects":[
                        {"id":"rect","name":"","params":{"width":100}},
                        {"id":"blur","name":"","params":{"size":0,"quality":1},"keyframes":{"size":[{"frame":0,"value":0},{"frame":20,"value":20}]}}
                    ]
                }]
            }"#,
        )
        .expect("project");
        let document = state.snapshot();
        let clip = &document.clips[0];
        let (catalog, _) = EffectCatalog::load();
        let projection =
            project_object_settings(&document, clip, 1, 20, &catalog, |index| index == 1);

        assert_eq!(projection.clip_label, "図形");
        assert!(!projection.effects[0].removable);
        assert!(projection.effects[1].removable);
        assert!(projection.effects[1].selected);
        let size = projection.effects[1]
            .controls
            .iter()
            .find(|control| control.param.as_deref() == Some("size"))
            .expect("size");
        assert!(size.keyframed);
        assert_eq!(size.number_value_at(&size.value.clone()), 10.0);
        assert_eq!((size.interval_start, size.interval_end), (0, 20));
        assert_eq!(size.start_value, json!(0));
        assert_eq!(size.end_value, json!(20));
        assert_eq!(size.keyframes.len(), 2);
    }

    #[test]
    fn audio_projection_keeps_base_controls_and_projects_the_plugin_stack() {
        let state = TimelineState::from_json(
            br#"{
                "version":3,
                "scenes":[{"id":1,"name":"Root","duration":300}],
                "clips":[{
                    "id":9,"sceneId":1,"type":"audio","start":20,"duration":100,"layer":0,
                    "effects":[{"id":"audio","name":"","params":{"source":"tone.wav","volume":1.0}}],
                    "audioPlugins":[{
                        "id":"CLAP:fixture:0","enabled":true,"params":{"0":0.25,"1":0.5},
                        "keyframes":{"0":[{"frame":0,"value":0.0},{"frame":20,"value":1.0}]},
                        "name":"Fixture Gain","format":"CLAP",
                        "parameterInfo":[
                            {"index":0,"name":"Gain","unit":"dB","minimum":0.0,"maximum":1.0,"default":0.25,"stepCount":101,"readOnly":false,"hidden":false},
                            {"index":1,"name":"Meter","unit":"","minimum":0.0,"maximum":1.0,"default":0.0,"stepCount":0,"readOnly":true,"hidden":true}
                        ]
                    }]
                }]
            }"#,
        )
        .expect("audio project");
        let document = state.snapshot();
        let clip = &document.clips[0];
        let (catalog, _) = EffectCatalog::load();
        let projection =
            project_object_settings(&document, clip, 1, 30, &catalog, |index| index == 0);

        assert!(projection.audio_plugin_mode);
        assert_eq!(projection.effects[0].id, "audio");
        assert!(!projection.effects[0].selected);
        assert_eq!(projection.audio_plugins.len(), 1);
        let plugin = &projection.audio_plugins[0];
        assert_eq!(plugin.name, "Fixture Gain");
        assert_eq!(plugin.format, "CLAP");
        assert!(plugin.selected);
        assert_eq!(plugin.controls.len(), 1);
        let gain = &plugin.controls[0];
        assert_eq!(gain.param.as_deref(), Some("0"));
        assert_eq!(gain.label, "Gain");
        assert_eq!(gain.unit, "dB");
        assert_eq!(gain.number_value_at(&gain.value.clone()), 0.5);
        assert_eq!(gain.step, Some(0.01));
        assert!(gain.keyframed);
    }
}
