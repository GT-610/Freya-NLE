use crate::keyframe::{NumericSegment, evaluate_numeric_segment};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum Request {
    Inspect {
        track: Value,
        fallback: Value,
        duration: i32,
    },
    Normalize {
        track: Value,
        fallback: Value,
        duration: i32,
    },
    Set {
        track: Value,
        fallback: Value,
        duration: i32,
        frame: i32,
        value: Value,
        options: Value,
    },
    Remove {
        track: Value,
        fallback: Value,
        duration: i32,
        frame: i32,
    },
    Move {
        track: Value,
        fallback: Value,
        duration: i32,
        old_frame: i32,
        new_frame: i32,
    },
    Sync {
        track: Value,
        fallback: Value,
        old_duration: i32,
        new_duration: i32,
    },
    Split {
        track: Value,
        fallback: Value,
        first_half_duration: i32,
        original_duration: i32,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    track: Value,
    flat: Vec<Value>,
    inferred_duration: i32,
    accepted: bool,
    changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    secondary_track: Option<Value>,
}

pub(crate) struct TrackMutation {
    pub(crate) track: Value,
    pub(crate) accepted: bool,
    pub(crate) changed: bool,
    pub(crate) base_value: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InspectedKeyframePoint {
    pub(crate) frame: i32,
    pub(crate) value: Value,
    pub(crate) interpolation: String,
    pub(crate) options: Value,
}

impl From<Response> for TrackMutation {
    fn from(response: Response) -> Self {
        Self {
            track: response.track,
            accepted: response.accepted,
            changed: response.changed,
            base_value: response.base_value,
        }
    }
}

fn integer(value: Option<&Value>, fallback: i32) -> i32 {
    let Some(value) = value.map(payload) else {
        return fallback;
    };
    if let Some(number) = value.as_i64().and_then(|number| i32::try_from(number).ok()) {
        return number;
    }
    if let Some(number) = value.as_u64().and_then(|number| i32::try_from(number).ok()) {
        return number;
    }
    if let Some(number) = value.as_f64()
        && number.is_finite()
        && number >= f64::from(i32::MIN)
        && number <= f64::from(i32::MAX)
    {
        return number as i32;
    }
    value
        .as_str()
        .and_then(|text| text.parse::<i32>().ok())
        .unwrap_or(fallback)
}

fn payload(value: &Value) -> &Value {
    value
        .as_object()
        .filter(|object| object.contains_key("$aviqtlType"))
        .and_then(|object| object.get("value"))
        .unwrap_or(value)
}

pub(crate) fn point_frame(point: &Value) -> i32 {
    integer(point.as_object().and_then(|point| point.get("frame")), 0)
}

fn point_value(point: &Value) -> Option<&Value> {
    point.as_object().and_then(|point| point.get("value"))
}

fn sort_points(points: &mut [Value]) {
    points.sort_by_key(point_frame);
}

fn is_structured(track: &Value) -> bool {
    track
        .as_object()
        .is_some_and(|track| track.contains_key("start"))
}

fn track_points(track: &Value) -> Vec<Value> {
    if is_structured(track) {
        track
            .as_object()
            .and_then(|track| track.get("points"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        track.as_array().cloned().unwrap_or_default()
    }
}

fn inferred_duration(track: &Value) -> i32 {
    let maximum = track_points(track)
        .iter()
        .map(point_frame)
        .max()
        .unwrap_or(0);
    maximum.saturating_add(1).max(1)
}

fn mode_number(point: &Map<String, Value>, name: &str, fallback: f64) -> f64 {
    point
        .get("modeParams")
        .and_then(Value::as_object)
        .and_then(|params| params.get(name))
        .map(payload)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .unwrap_or(fallback)
}

fn mode_integer(point: &Map<String, Value>, name: &str, fallback: i32) -> i32 {
    integer(
        point
            .get("modeParams")
            .and_then(Value::as_object)
            .and_then(|params| params.get(name)),
        fallback,
    )
}

fn custom_points(point: &Map<String, Value>) -> Vec<f64> {
    if let Some(points) = point.get("points").and_then(Value::as_array) {
        let parsed: Vec<_> = points
            .iter()
            .map(payload)
            .filter_map(Value::as_f64)
            .collect();
        if parsed.len() >= 6 && parsed.len() % 6 == 0 {
            return parsed;
        }
    }
    let params = point.get("modeParams").and_then(Value::as_object);
    vec![
        params
            .and_then(|params| params.get("bzx1"))
            .or_else(|| point.get("bzx1"))
            .map(payload)
            .and_then(Value::as_f64)
            .unwrap_or(0.33),
        params
            .and_then(|params| params.get("bzy1"))
            .or_else(|| point.get("bzy1"))
            .map(payload)
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        params
            .and_then(|params| params.get("bzx2"))
            .or_else(|| point.get("bzx2"))
            .map(payload)
            .and_then(Value::as_f64)
            .unwrap_or(0.66),
        params
            .and_then(|params| params.get("bzy2"))
            .or_else(|| point.get("bzy2"))
            .map(payload)
            .and_then(Value::as_f64)
            .unwrap_or(1.0),
        1.0,
        1.0,
    ]
}

pub(crate) fn parse_hex_color(value: &str) -> Option<[u8; 4]> {
    let hex = value.strip_prefix('#')?;
    let parsed = u32::from_str_radix(hex, 16).ok()?;
    match hex.len() {
        6 => Some([
            255,
            ((parsed >> 16) & 0xff) as u8,
            ((parsed >> 8) & 0xff) as u8,
            (parsed & 0xff) as u8,
        ]),
        8 => Some([
            ((parsed >> 24) & 0xff) as u8,
            ((parsed >> 16) & 0xff) as u8,
            ((parsed >> 8) & 0xff) as u8,
            (parsed & 0xff) as u8,
        ]),
        _ => None,
    }
}

fn interpolate_color(first: &str, second: &str, progress: f64) -> Option<Value> {
    let first = parse_hex_color(first)?;
    let second = parse_hex_color(second)?;
    let mut result = [0_u8; 4];
    for index in 0..4 {
        let value = f64::from(first[index])
            + (f64::from(second[index]) - f64::from(first[index])) * progress;
        result[index] = value.clamp(0.0, 255.0) as u8;
    }
    Some(Value::String(format!(
        "#{:02x}{:02x}{:02x}{:02x}",
        result[0], result[1], result[2], result[3]
    )))
}

fn evaluate_track(points: &[Value], frame: i32, fallback: &Value) -> Value {
    if points.is_empty() {
        return fallback.clone();
    }
    if frame <= point_frame(&points[0]) {
        return point_value(&points[0])
            .cloned()
            .unwrap_or_else(|| fallback.clone());
    }
    if frame >= point_frame(&points[points.len() - 1]) {
        return point_value(&points[points.len() - 1])
            .cloned()
            .unwrap_or_else(|| fallback.clone());
    }
    // Resolved points are sorted. The first point >= frame ends the first
    // matching segment, even when multiple points share that frame.
    let right = points.partition_point(|point| point_frame(point) < frame);
    let pair = &points[right - 1..=right];
    let first_frame = point_frame(&pair[0]);
    let second_frame = point_frame(&pair[1]);
    let first_value = point_value(&pair[0]).unwrap_or(fallback);
    let second_value = point_value(&pair[1]).unwrap_or(fallback);
    let empty = Map::new();
    let first = pair[0].as_object().unwrap_or(&empty);
    let interpolation = first
        .get("interp")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if interpolation == "none" {
        return if frame < second_frame {
            first_value.clone()
        } else {
            second_value.clone()
        };
    }
    let points = if matches!(interpolation, "custom" | "bezier") {
        custom_points(first)
    } else {
        Vec::new()
    };
    if let (Some(first_number), Some(second_number)) = (
        payload(first_value).as_f64(),
        payload(second_value).as_f64(),
    ) {
        return serde_json::Number::from_f64(evaluate_numeric_segment(NumericSegment {
            interpolation,
            first_value: first_number,
            second_value: second_number,
            first_frame,
            second_frame,
            frame,
            custom_points: &points,
            amplitude: mode_number(first, "amplitude", 1.0),
            period: mode_number(first, "period", 0.3),
            step_frames: mode_integer(first, "stepFrames", 1).max(1),
        }))
        .map(Value::Number)
        .unwrap_or_else(|| first_value.clone());
    }
    if let (Some(first_color), Some(second_color)) = (
        payload(first_value).as_str(),
        payload(second_value).as_str(),
    ) {
        let progress = evaluate_numeric_segment(NumericSegment {
            interpolation,
            first_value: 0.0,
            second_value: 1.0,
            first_frame,
            second_frame,
            frame,
            custom_points: &points,
            amplitude: mode_number(first, "amplitude", 1.0),
            period: mode_number(first, "period", 0.3),
            step_frames: mode_integer(first, "stepFrames", 1).max(1),
        });
        if let Some(color) = interpolate_color(first_color, second_color, progress) {
            return color;
        }
    }
    // Discrete values hold until the next keyframe, not through it.
    if frame == second_frame {
        second_value.clone()
    } else {
        first_value.clone()
    }
}

pub(crate) fn resolve_track(track: &Value, fallback: &Value, duration: i32) -> Vec<Value> {
    flatten(&normalize_track(track, fallback, duration))
}

pub(crate) fn evaluate_resolved_track(points: &[Value], frame: i32, fallback: &Value) -> Value {
    evaluate_track(points, frame, fallback)
}

pub(crate) fn inspect_track(
    track: &Value,
    fallback: &Value,
    duration: i32,
) -> Vec<InspectedKeyframePoint> {
    flatten(&normalize_track(track, fallback, duration))
        .into_iter()
        .map(|point| {
            let object = point.as_object().cloned().unwrap_or_default();
            // Match the evaluator: a missing interp behaves as linear there,
            // so inspection must report it the same way.
            let interpolation = object
                .get("interp")
                .and_then(Value::as_str)
                .unwrap_or("linear")
                .to_owned();
            let mut options = Map::new();
            options.insert("interp".to_owned(), Value::String(interpolation.clone()));
            if interpolation == "custom" || interpolation == "bezier" {
                options.insert(
                    "points".to_owned(),
                    Value::Array(
                        custom_points(&object)
                            .into_iter()
                            .filter_map(serde_json::Number::from_f64)
                            .map(Value::Number)
                            .collect(),
                    ),
                );
            } else if let Some(points) = object.get("points") {
                options.insert("points".to_owned(), points.clone());
            }
            if let Some(mode_params) = object.get("modeParams") {
                options.insert("modeParams".to_owned(), mode_params.clone());
            }
            InspectedKeyframePoint {
                frame: point_frame(&point),
                value: point_value(&point)
                    .cloned()
                    .unwrap_or_else(|| fallback.clone()),
                interpolation,
                options: Value::Object(options),
            }
        })
        .collect()
}

pub(crate) fn evaluate_document_track(
    track: &Value,
    fallback: &Value,
    duration: i32,
    frame: i32,
) -> Value {
    let points = resolve_track(track, fallback, duration);
    evaluate_resolved_track(&points, frame, fallback)
}

const MIDPOINT_MARKER: &str = "_midpointFrame";

fn is_midpoint_keyframe(point: &Value) -> bool {
    point.get(MIDPOINT_MARKER) == Some(&Value::Bool(true))
}

fn stored_points_mut(track: &mut Value) -> Option<&mut Vec<Value>> {
    match track {
        Value::Array(points) => Some(points),
        Value::Object(track) => track.get_mut("points").and_then(Value::as_array_mut),
        _ => None,
    }
}

/// Inserts a keyframe that marks an object midpoint. Only linear and stepped segments can be
/// split without changing their interpolation semantics.
pub(crate) fn insert_midpoint_keyframe(
    track: &Value,
    fallback: &Value,
    duration: i32,
    frame: i32,
) -> Option<Value> {
    let flattened = resolve_track(track, fallback, duration);
    if flattened.iter().any(|point| point_frame(point) == frame) {
        return None;
    }
    let left = flattened
        .iter()
        .rposition(|point| point_frame(point) < frame)?;
    let left_point = flattened[left].as_object()?;
    let interpolation = left_point
        .get("interp")
        .and_then(Value::as_str)
        .unwrap_or("linear");
    if interpolation != "none" {
        if interpolation != "linear" {
            return None;
        }
        let numeric_values = flattened[left..]
            .iter()
            .take(2)
            .filter_map(|point| point_value(point))
            .all(|value| payload(value).as_f64().is_some());
        if !numeric_values {
            return None;
        }
    }
    let value = evaluate_track(&flattened, frame, fallback);
    let mut keyframe = Map::new();
    keyframe.insert("frame".to_owned(), Value::from(frame));
    keyframe.insert("value".to_owned(), value);
    keyframe.insert("interp".to_owned(), Value::String(interpolation.to_owned()));
    keyframe.insert(MIDPOINT_MARKER.to_owned(), Value::Bool(true));

    // Sample the current clip, but keep the entire stored track. In particular, keeping
    // legacy arrays avoids losing frame-zero controls or changing how they are interpreted.
    let mut updated = track.clone();
    if is_structured(&updated) {
        updated
            .as_object_mut()?
            .entry("points")
            .or_insert_with(|| Value::Array(Vec::new()));
    }
    let points = stored_points_mut(&mut updated)?;
    points.push(Value::Object(keyframe));
    sort_points(points);
    Some(updated)
}

pub(crate) fn remap_midpoint_keyframes(
    track: &Value,
    fallback: &Value,
    duration: i32,
    mapping: &[(i32, Option<i32>)],
) -> Value {
    let mut remapped = track.clone();
    let Some(points) = stored_points_mut(&mut remapped) else {
        return remapped;
    };
    let targets: Vec<_> = mapping
        .iter()
        .filter_map(|(source, target)| {
            let target = (*target)?;
            points
                .iter()
                .any(|point| point_frame(point) == *source && is_midpoint_keyframe(point))
                .then_some(target)
        })
        .collect();
    points.retain(|point| {
        !is_midpoint_keyframe(point)
            || !mapping
                .iter()
                .any(|(source, _)| point_frame(point) == *source)
    });
    for target in targets {
        if let Some(updated) = insert_midpoint_keyframe(&remapped, fallback, duration, target) {
            remapped = updated;
        }
    }
    remapped
}

fn normalize_track(track: &Value, fallback: &Value, duration: i32) -> Value {
    let duration = duration.max(1);
    if is_structured(track) {
        let mut normalized = track.as_object().cloned().unwrap_or_default();
        let mut start = normalized
            .get("start")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        start.insert("frame".to_owned(), Value::from(0));
        start
            .entry("value".to_owned())
            .or_insert_with(|| fallback.clone());
        let mut points = track_points(track);
        points.retain(|point| {
            let frame = point_frame(point);
            frame > 0 && frame <= duration
        });
        sort_points(&mut points);
        normalized.insert("start".to_owned(), Value::Object(start));
        normalized.insert("points".to_owned(), Value::Array(points));
        return Value::Object(normalized);
    }

    let mut legacy = track_points(track);
    sort_points(&mut legacy);
    let mut start = Map::new();
    start.insert("frame".to_owned(), Value::from(0));
    // A generated point must not influence the synthetic start of a legacy array.
    let start_value = if legacy.iter().any(is_midpoint_keyframe) {
        let authored: Vec<_> = legacy
            .iter()
            .filter(|point| !is_midpoint_keyframe(point))
            .cloned()
            .collect();
        evaluate_track(&authored, 0, fallback)
    } else {
        evaluate_track(&legacy, 0, fallback)
    };
    start.insert("value".to_owned(), start_value);
    let start_interpolation = legacy
        .iter()
        .find(|point| point_frame(point) == 0)
        .and_then(Value::as_object)
        .and_then(|point| point.get("interp"))
        .and_then(Value::as_str)
        .unwrap_or("linear");
    start.insert(
        "interp".to_owned(),
        Value::String(start_interpolation.to_owned()),
    );
    legacy.retain(|point| {
        let frame = point_frame(point);
        frame > 0 && frame <= duration
    });
    let mut normalized = Map::new();
    normalized.insert("start".to_owned(), Value::Object(start));
    normalized.insert("points".to_owned(), Value::Array(legacy));
    Value::Object(normalized)
}

fn flatten(track: &Value) -> Vec<Value> {
    let Some(track) = track.as_object() else {
        return Vec::new();
    };
    let mut points = Vec::new();
    points.push(
        track
            .get("start")
            .cloned()
            .unwrap_or(Value::Object(Map::new())),
    );
    points.extend(
        track
            .get("points")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    );
    sort_points(&mut points);
    points
}

fn response(track: Value, accepted: bool, changed: bool) -> Response {
    let duration = inferred_duration(&track);
    Response {
        flat: flatten(&track),
        inferred_duration: duration,
        track,
        accepted,
        changed,
        base_value: None,
        secondary_track: None,
    }
}

fn apply(request: Request) -> Response {
    match request {
        Request::Inspect {
            track,
            fallback,
            duration,
        }
        | Request::Normalize {
            track,
            fallback,
            duration,
        } => {
            let duration = if duration > 0 {
                duration
            } else {
                inferred_duration(&track)
            };
            response(normalize_track(&track, &fallback, duration), true, false)
        }
        Request::Set {
            track,
            fallback,
            duration,
            frame,
            value,
            options,
        } => {
            let duration = if duration > 0 {
                duration
            } else {
                inferred_duration(&track).max(frame.saturating_add(1))
            };
            let mut normalized = normalize_track(&track, &fallback, duration);
            let Some(object) = normalized.as_object_mut() else {
                return response(track, false, false);
            };
            let options = options.as_object().cloned().unwrap_or_default();
            if frame <= 0 {
                let Some(start) = object.get_mut("start").and_then(Value::as_object_mut) else {
                    return response(track, false, false);
                };
                start.insert("value".to_owned(), value.clone());
                let interpolation = options
                    .get("interp")
                    .cloned()
                    .or_else(|| start.get("interp").cloned())
                    .unwrap_or_else(|| Value::String("none".to_owned()));
                start.insert("interp".to_owned(), interpolation);
                if !options.is_empty() {
                    for name in ["points", "modeParams"] {
                        start.remove(name);
                        if let Some(value) = options.get(name) {
                            start.insert(name.to_owned(), value.clone());
                        }
                    }
                }
                let mut result = response(normalized, true, true);
                result.base_value = Some(value);
                return result;
            }
            let mut keyframe = Map::new();
            keyframe.insert("frame".to_owned(), Value::from(frame));
            keyframe.insert("value".to_owned(), value);
            keyframe.insert(
                "interp".to_owned(),
                options
                    .get("interp")
                    .cloned()
                    .unwrap_or_else(|| Value::String("none".to_owned())),
            );
            for name in ["points", "modeParams"] {
                if let Some(value) = options.get(name) {
                    keyframe.insert(name.to_owned(), value.clone());
                }
            }
            let Some(points) = object.get_mut("points").and_then(Value::as_array_mut) else {
                return response(track, false, false);
            };
            if let Some(index) = points.iter().position(|point| point_frame(point) == frame) {
                points[index] = Value::Object(keyframe);
            } else {
                points.push(Value::Object(keyframe));
            }
            sort_points(points);
            response(normalized, true, true)
        }
        Request::Remove {
            track,
            fallback,
            duration,
            frame,
        } => {
            let duration = if duration > 0 {
                duration
            } else {
                inferred_duration(&track)
            };
            let mut normalized = normalize_track(&track, &fallback, duration);
            if frame <= 0 {
                return response(normalized, false, false);
            }
            let Some(points) = normalized
                .as_object_mut()
                .and_then(|track| track.get_mut("points"))
                .and_then(Value::as_array_mut)
            else {
                return response(track, false, false);
            };
            let previous_length = points.len();
            points.retain(|point| point_frame(point) != frame);
            let changed = previous_length != points.len();
            response(normalized, changed, changed)
        }
        Request::Move {
            track,
            fallback,
            duration,
            old_frame,
            new_frame,
        } => {
            let duration = if duration > 0 {
                duration.max(new_frame.saturating_add(1))
            } else {
                inferred_duration(&track).max(new_frame.saturating_add(1))
            };
            let mut normalized = normalize_track(&track, &fallback, duration);
            if old_frame == new_frame {
                return response(normalized, true, false);
            }
            if old_frame <= 0 || new_frame <= 0 {
                return response(normalized, false, false);
            }
            let Some(points) = normalized
                .as_object_mut()
                .and_then(|track| track.get_mut("points"))
                .and_then(Value::as_array_mut)
            else {
                return response(track, false, false);
            };
            if points.iter().any(|point| point_frame(point) == new_frame) {
                return response(normalized, false, false);
            }
            let Some(source) = points
                .iter()
                .position(|point| point_frame(point) == old_frame)
            else {
                return response(normalized, false, false);
            };
            let Some(source_point) = points[source].as_object_mut() else {
                return response(track, false, false);
            };
            source_point.insert("frame".to_owned(), Value::from(new_frame));
            source_point.remove(MIDPOINT_MARKER);
            sort_points(points);
            response(normalized, true, true)
        }
        Request::Sync {
            track,
            fallback,
            old_duration,
            new_duration,
        } => {
            let was_structured = is_structured(&track);
            let was_legacy = track.is_array();
            let mut normalized = if was_legacy {
                track.clone()
            } else if was_structured {
                let mut track = track.as_object().cloned().unwrap_or_default();
                let mut start = track
                    .get("start")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                start.insert("frame".to_owned(), Value::from(0));
                start.entry("value".to_owned()).or_insert(fallback);
                track.insert("start".to_owned(), Value::Object(start));
                track
                    .entry("points".to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()));
                Value::Object(track)
            } else {
                let mut start = Map::new();
                start.insert("frame".to_owned(), Value::from(0));
                start.insert("value".to_owned(), fallback);
                start.insert("interp".to_owned(), Value::String("none".to_owned()));
                Value::Object(Map::from_iter([
                    ("start".to_owned(), Value::Object(start)),
                    ("points".to_owned(), Value::Array(Vec::new())),
                ]))
            };
            let mut changed = !was_structured && !was_legacy;
            if old_duration > 0 && old_duration != new_duration {
                let Some(points) = stored_points_mut(&mut normalized) else {
                    return response(track, false, false);
                };
                if let Some(point) = points.iter_mut().find(|point| {
                    point_frame(point) == old_duration && !is_midpoint_keyframe(point)
                }) {
                    let Some(point) = point.as_object_mut() else {
                        return response(track, false, false);
                    };
                    point.insert("frame".to_owned(), Value::from(new_duration));
                    sort_points(points);
                    changed = true;
                }
            }
            response(normalized, true, changed)
        }
        Request::Split {
            track,
            fallback,
            first_half_duration,
            original_duration,
        } => {
            if original_duration < 1 {
                let normalized = normalize_track(&track, &fallback, 1);
                let mut result = response(normalized, false, false);
                result.secondary_track = Some(Value::Object(Map::new()));
                return result;
            }
            let normalized = normalize_track(&track, &fallback, original_duration);
            let flat = flatten(&normalized);
            let original = normalized.as_object().cloned().unwrap_or_default();
            let start = original
                .get("start")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let points = original
                .get("points")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let first_end = first_half_duration.saturating_sub(1).max(0);
            let second_duration = original_duration.saturating_sub(first_half_duration).max(1);
            let second_end = second_duration.saturating_sub(1).max(0);

            let first_points: Vec<_> = points
                .iter()
                .filter(|point| {
                    let frame = point_frame(point);
                    frame > 0 && frame <= first_end
                })
                .cloned()
                .collect();
            let first_track = Value::Object(Map::from_iter([
                ("start".to_owned(), Value::Object(start.clone())),
                ("points".to_owned(), Value::Array(first_points)),
            ]));

            let mut second_start = Map::new();
            second_start.insert("frame".to_owned(), Value::from(0));
            second_start.insert(
                "value".to_owned(),
                evaluate_track(&flat, first_half_duration, &fallback),
            );
            second_start.insert(
                "interp".to_owned(),
                start
                    .get("interp")
                    .cloned()
                    .unwrap_or_else(|| Value::String("none".to_owned())),
            );
            let mut second_points = Vec::new();
            for mut point in points {
                let frame = point_frame(&point);
                if frame > first_half_duration
                    && frame <= original_duration.saturating_sub(1).max(0)
                {
                    let next_frame = frame - first_half_duration;
                    if next_frame > 0 && next_frame <= second_end {
                        let is_object = point.is_object();
                        if !is_object {
                            let mut result = response(track, false, false);
                            result.secondary_track = Some(Value::Object(Map::new()));
                            return result;
                        }
                        if let Value::Object(object) = &mut point {
                            object.insert("frame".to_owned(), Value::from(next_frame));
                        }
                        second_points.push(point);
                    }
                }
            }
            let second_track = Value::Object(Map::from_iter([
                ("start".to_owned(), Value::Object(second_start)),
                ("points".to_owned(), Value::Array(second_points)),
            ]));
            let mut result = response(first_track, true, true);
            result.secondary_track = Some(second_track);
            result
        }
    }
}

pub(crate) fn sync_track(
    track: Value,
    fallback: Value,
    old_duration: i32,
    new_duration: i32,
) -> Value {
    apply(Request::Sync {
        track,
        fallback,
        old_duration,
        new_duration,
    })
    .track
}

pub(crate) fn set_track(
    track: Value,
    fallback: Value,
    duration: i32,
    frame: i32,
    value: Value,
    options: Value,
) -> TrackMutation {
    apply(Request::Set {
        track,
        fallback,
        duration,
        frame,
        value,
        options,
    })
    .into()
}

pub(crate) fn remove_track(
    track: Value,
    fallback: Value,
    duration: i32,
    frame: i32,
) -> TrackMutation {
    apply(Request::Remove {
        track,
        fallback,
        duration,
        frame,
    })
    .into()
}

pub(crate) fn move_track(
    track: Value,
    fallback: Value,
    duration: i32,
    old_frame: i32,
    new_frame: i32,
) -> TrackMutation {
    apply(Request::Move {
        track,
        fallback,
        duration,
        old_frame,
        new_frame,
    })
    .into()
}

pub(crate) fn split_track(
    track: Value,
    fallback: Value,
    first_half_duration: i32,
    original_duration: i32,
) -> Option<(Value, Value)> {
    let response = apply(Request::Split {
        track,
        fallback,
        first_half_duration,
        original_duration,
    });
    response
        .accepted
        .then(|| (response.track, response.secondary_track.unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn duplicate_frames_use_the_first_matching_segment_then_the_last_start() {
        let points = [
            json!({"frame":0, "value":1, "interp":"none"}),
            json!({"frame":5, "value":2}),
            json!({"frame":5, "value":3, "interp":"none"}),
            json!({"frame":10, "value":4}),
            json!({"frame":10, "value":5}),
        ];
        for (frame, expected) in [(4, 1), (5, 2), (6, 3), (10, 5)] {
            assert_eq!(
                evaluate_resolved_track(&points, frame, &Value::Null),
                expected
            );
        }
    }

    #[test]
    fn midpoint_keyframes_split_linear_tracks_without_changing_values() {
        let track = json!({
            "start": {"frame": 0, "value": 0.0, "interp": "linear"},
            "points": [{"frame": 10, "value": 100.0, "interp": "linear"}]
        });
        let split = insert_midpoint_keyframe(&track, &json!(0.0), 11, 4).expect("linear split");
        assert_eq!(
            evaluate_document_track(&track, &json!(0.0), 11, 2),
            evaluate_document_track(&split, &json!(0.0), 11, 2)
        );
        assert_eq!(
            evaluate_document_track(&track, &json!(0.0), 11, 7),
            evaluate_document_track(&split, &json!(0.0), 11, 7)
        );
        assert_eq!(split["points"][0]["value"], json!(40.0));
        assert_eq!(split["points"][0][MIDPOINT_MARKER], json!(true));
        let removed = remap_midpoint_keyframes(&split, &json!(0.0), 11, &[(4, None)]);
        assert_eq!(
            evaluate_document_track(&track, &json!(0.0), 11, 7),
            evaluate_document_track(&removed, &json!(0.0), 11, 7)
        );
    }

    #[test]
    fn midpoint_does_not_overwrite_existing_points_and_rejects_curved_segments() {
        let existing = json!({
            "start": {"frame": 0, "value": 0.0, "interp": "linear"},
            "points": [{"frame": 5, "value": 77.0, "interp": "linear"}]
        });
        assert!(insert_midpoint_keyframe(&existing, &json!(0.0), 6, 5).is_none());
        let curved = json!({
            "start": {"frame": 0, "value": 0.0, "interp": "ease_in_cubic"},
            "points": [{"frame": 10, "value": 100.0, "interp": "linear"}]
        });
        assert!(insert_midpoint_keyframe(&curved, &json!(0.0), 11, 5).is_none());
        let color = json!({
            "start": {"frame": 0, "value": "#000000", "interp": "linear"},
            "points": [{"frame": 10, "value": "#ffffff", "interp": "linear"}]
        });
        assert!(insert_midpoint_keyframe(&color, &json!("#000000"), 11, 5).is_none());
    }

    #[test]
    fn midpoint_preserves_legacy_controls_and_future_points() {
        let track = json!([
            {"frame": 0, "value": 0.0, "interp": "custom",
                "points": [0.25, 0.0, 0.75, 0.0], "modeParams": {"amplitude": 0.5}},
            {"frame": 4, "value": 10.0, "interp": "linear"},
            {"frame": 40, "value": 80.0, "interp": "linear"}
        ]);
        let fallback = json!(0.0);
        let updated = insert_midpoint_keyframe(&track, &fallback, 20, 6).expect("insert");
        assert_eq!(updated[0], track[0]);
        assert_eq!(updated[2]["value"], json!(10.0));
        assert_eq!(updated[3], track[2]);
        for frame in 0..20 {
            assert_eq!(
                evaluate_document_track(&updated, &fallback, 20, frame),
                evaluate_document_track(&track, &fallback, 20, frame)
            );
        }
        let extended = sync_track(updated, fallback.clone(), 20, 45);
        assert_eq!(extended[0], track[0]);
        assert_eq!(
            remap_midpoint_keyframes(&extended, &fallback, 45, &[(6, None)]),
            track
        );
    }

    #[test]
    fn midpoint_removal_never_removes_an_unmarked_user_point() {
        let track = json!({
            "start": {"frame": 0, "value": 0.0, "interp": "linear"},
            "points": [{"frame": 5, "value": 77.0, "interp": "linear"}]
        });
        assert_eq!(
            remap_midpoint_keyframes(&track, &json!(0.0), 11, &[(5, None)]),
            track
        );
    }

    #[test]
    fn normalizes_and_mutates_legacy_tracks() {
        let inspected = apply(Request::Inspect {
            track: json!([
                {"frame": 20, "value": 20.0, "interp": "none"},
                {"frame": 0, "value": 0.0, "interp": "linear"},
                {"frame": 10, "value": 10.0, "interp": "linear"}
            ]),
            fallback: json!(5.0),
            duration: 21,
        });
        assert_eq!(inspected.flat.len(), 3);
        assert_eq!(point_frame(&inspected.flat[0]), 0);
        assert_eq!(point_frame(&inspected.flat[2]), 20);

        let endpoint = apply(Request::Inspect {
            track: json!([
                {"frame": 0, "value": 0.0, "interp": "linear"},
                {"frame": 20, "value": 20.0, "interp": "none"}
            ]),
            fallback: json!(0.0),
            duration: 20,
        });
        assert_eq!(
            endpoint.flat.iter().map(point_frame).collect::<Vec<_>>(),
            [0, 20]
        );

        let set = apply(Request::Set {
            track: inspected.track,
            fallback: json!(0.0),
            duration: 21,
            frame: 15,
            value: json!(15.0),
            options: json!({"interp": "custom", "points": [0.33, 0.0, 0.66, 1.0, 1.0, 1.0]}),
        });
        assert!(set.accepted && set.changed);
        assert_eq!(
            set.flat.iter().map(point_frame).collect::<Vec<_>>(),
            [0, 10, 15, 20]
        );

        let moved = apply(Request::Move {
            track: set.track,
            fallback: json!(0.0),
            duration: 21,
            old_frame: 15,
            new_frame: 8,
        });
        assert!(moved.accepted && moved.changed);
        assert_eq!(
            moved.flat.iter().map(point_frame).collect::<Vec<_>>(),
            [0, 8, 10, 20]
        );
    }

    #[test]
    fn setting_the_start_keyframe_replaces_interpolation_options() {
        let random = apply(Request::Set {
            track: json!({
                "start": {
                    "frame": 0,
                    "value": 0.0,
                    "interp": "custom",
                    "points": [0.33, 0.0, 0.66, 1.0, 1.0, 1.0]
                },
                "points": [{"frame": 10, "value": 10.0, "interp": "none"}]
            }),
            fallback: json!(0.0),
            duration: 10,
            frame: 0,
            value: json!(1.0),
            options: json!({"interp": "random", "modeParams": {"stepFrames": 3}}),
        });
        assert_eq!(random.track["start"]["interp"], "random");
        assert_eq!(random.track["start"]["modeParams"]["stepFrames"], 3);
        assert!(random.track["start"].get("points").is_none());

        let custom = apply(Request::Set {
            track: random.track,
            fallback: json!(0.0),
            duration: 10,
            frame: 0,
            value: json!(2.0),
            options: json!({
                "interp": "custom",
                "points": [0.2, -0.1, 0.8, 1.1, 1.0, 1.0]
            }),
        });
        assert_eq!(custom.track["start"]["interp"], "custom");
        assert_eq!(
            custom.track["start"]["points"],
            json!([0.2, -0.1, 0.8, 1.1, 1.0, 1.0])
        );
        assert!(custom.track["start"].get("modeParams").is_none());

        let value_only = apply(Request::Set {
            track: custom.track,
            fallback: json!(0.0),
            duration: 10,
            frame: 0,
            value: json!(3.0),
            options: json!({}),
        });
        assert_eq!(value_only.track["start"]["value"], 3.0);
        assert_eq!(value_only.track["start"]["interp"], "custom");
        assert_eq!(
            value_only.track["start"]["points"],
            json!([0.2, -0.1, 0.8, 1.1, 1.0, 1.0])
        );
    }

    #[test]
    fn sync_and_split_preserve_domain_values() {
        let track = json!({
            "start": {"frame": 0, "value": 0.0, "interp": "linear"},
            "points": [
                {"frame": 9, "value": 90.0, "interp": "linear"},
                {"frame": 10, "value": 100.0, "interp": "linear"},
                {"frame": 20, "value": 200.0, "interp": "none"}
            ]
        });
        let synced = apply(Request::Sync {
            track: track.clone(),
            fallback: json!(0.0),
            old_duration: 20,
            new_duration: 30,
        });
        assert_eq!(
            synced.flat.iter().map(point_frame).collect::<Vec<_>>(),
            [0, 9, 10, 30]
        );

        let split = apply(Request::Split {
            track,
            fallback: json!(0.0),
            first_half_duration: 10,
            original_duration: 21,
        });
        assert_eq!(
            split.flat.iter().map(point_frame).collect::<Vec<_>>(),
            [0, 9]
        );
        let second = split.secondary_track.unwrap();
        assert_eq!(second["start"]["value"].as_f64(), Some(100.0));
        assert_eq!(second["points"][0]["frame"].as_i64(), Some(10));
        assert_eq!(second["points"][0]["value"].as_f64(), Some(200.0));
    }

    #[test]
    fn split_keeps_the_terminal_valid_frame_but_drops_the_duration_endpoint() {
        let track = json!({
            "start": {"frame": 0, "value": 0.0, "interp": "linear"},
            "points": [
                {"frame": 20, "value": 20.0, "interp": "linear"},
                {"frame": 21, "value": 21.0, "interp": "none"}
            ]
        });
        let split = apply(Request::Split {
            track,
            fallback: json!(0.0),
            first_half_duration: 10,
            original_duration: 21,
        });
        let second = split.secondary_track.unwrap();
        let points = second["points"].as_array().unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0]["frame"].as_i64(), Some(10));
        assert_eq!(points[0]["value"].as_f64(), Some(20.0));
    }

    #[test]
    fn evaluates_typed_numeric_discrete_and_color_tracks() {
        let integer_endpoint = evaluate_document_track(
            &json!([
                {"frame": 0, "value": {"$aviqtlType": "int", "value": 10}, "interp": "linear"},
                {"frame": 10, "value": {"$aviqtlType": "int", "value": 20}, "interp": "linear"}
            ]),
            &json!({"$aviqtlType": "int", "value": 0}),
            10,
            0,
        );
        assert_eq!(integer_endpoint["$aviqtlType"], "int");
        assert_eq!(integer_endpoint["value"], 10);

        let held = evaluate_document_track(
            &json!([
                {"frame": 0, "value": "first", "interp": "none"},
                {"frame": 10, "value": "second", "interp": "none"}
            ]),
            &json!("fallback"),
            10,
            5,
        );
        assert_eq!(held, "first");

        let color = evaluate_document_track(
            &json!([
                {"frame": 0, "value": "#ff0000", "interp": "linear"},
                {"frame": 10, "value": "#0000ff", "interp": "linear"}
            ]),
            &json!("#000000"),
            10,
            5,
        );
        assert_eq!(color, "#ff7f007f");
    }

    #[test]
    fn interior_keys_still_use_numeric_and_color_interpolation() {
        // At an even step, alternate selects the first value of the segment.
        for (first, second, expected) in [
            (json!(3), json!(8), json!(3.0)),
            (json!("#ff0000"), json!("#0000ff"), json!("#ffff0000")),
        ] {
            let track = json!([
                {"frame": 0, "value": first, "interp": "alternate"},
                {"frame": 10, "value": second},
                {"frame": 20, "value": first}
            ]);
            assert_eq!(
                evaluate_document_track(&track, &Value::Null, 30, 10),
                expected
            );
        }
    }

    #[test]
    fn evaluates_authored_boolean_at_an_interior_keyframe() {
        let track = json!({
            "start": {"frame": 0, "value": false, "interp": "linear"},
            "points": [
                {"frame": 10, "value": true, "interp": "linear"},
                {"frame": 20, "value": false, "interp": "linear"}
            ]
        });
        assert_eq!(evaluate_document_track(&track, &json!(false), 20, 9), false);
        assert_eq!(evaluate_document_track(&track, &json!(false), 20, 10), true);
        assert_eq!(evaluate_document_track(&track, &json!(false), 20, 11), true);
        assert_eq!(
            evaluate_document_track(&track, &json!(false), 20, 20),
            false
        );
    }
}
