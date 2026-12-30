//! Imports AviUtl ExEdit object files into project clips.
//!
//! The object-file reader lives in `freya_nle_core::exo` and is purely textual. This module
//! is the part that knows what the names mean: it maps ExEdit's localized object and filter
//! names onto catalogue entries, converts parameter units, turns ExEdit's start/end trackbar
//! ranges into keyframes, and preserves everything it cannot translate as a disabled
//! placeholder so the source file's own settings stay visible in the project.
//!
//! Translation is deliberately conservative. A filter is only converted when both the name
//! and the parameter semantics are known (see `exo_mapping`); guessing would silently change
//! the picture, while a placeholder is visible in the effect stack and can be inspected.

use crate::effect_catalog::EffectCatalog;
use crate::exo_mapping::{
    BLEND_MODES, DRAWING_TRACKS, FilterMapping, ObjectMapping, TrackMapping, filter_mapping,
    is_drawing_filter, object_mapping,
};
use crate::script_catalog::ScriptCatalog;
use freya_nle_core::api::{
    ClipDocument, EffectDocument, EffectMetadata, ProjectDocument, SceneDocument,
};
use freya_nle_core::exo::{
    DialogKind, ExoFile, ExoFilter, ExoObject, MAX_SCRIPT_BODY_BYTES, MotionBudget, MotionContext,
    MotionSample, ScriptEntry, TextEncoding, TrackValue, dialog_items, evaluate_motion,
    is_dialog_literal,
};
use serde_json::{Map, Value, json};
use std::{cell::Cell, collections::BTreeMap};

/// Catalogue id used for an object or filter this build cannot translate.
pub const PLACEHOLDER_ID: &str = "aviutl.exo.placeholder";

/// Extensions used when looking for a media path inside an object's `_exdata` blob.
const MEDIA_EXTENSIONS: &[&str] = &[
    "avi", "bmp", "flac", "gif", "jpeg", "jpg", "m4a", "mkv", "mov", "mp3", "mp4", "ogg", "png",
    "wav", "webm", "wmv",
];

/// Largest object file this importer will read. Real files are a few hundred kilobytes; the
/// cap keeps a malformed or hostile path from allocating without bound.
pub const MAX_OBJECT_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Charge each embedded copy, even when multiple objects refer to the same file.
const SCRIPT_SOURCE_BUDGET: usize = 16 * 1024 * 1024;
/// Bounds optional descriptions across running scripts and placeholders.
const SCRIPT_METADATA_BUDGET: usize = 8 * 1024 * 1024;

/// Reads and parses an AviUtl object file from disk.
pub fn load_object_file(path: &std::path::Path) -> Result<ExoFile, String> {
    let bytes = crate::file_io::read_bounded(path, MAX_OBJECT_FILE_BYTES)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    ExoFile::parse(&bytes).map_err(|error| format!("{}: {error}", path.display()))
}

/// The first frame and lowest layer the file's objects occupy, in 0-based timeline units.
///
/// AviUtl places a dropped object file relative to its earliest object, and appends an
/// imported one after the current data, so both cases need to know where the file starts
/// rather than assuming frame zero.
pub fn file_anchor(file: &ExoFile) -> (i32, i32) {
    let frame = file
        .objects
        .iter()
        .map(|object| object.start.saturating_sub(1))
        .min()
        .unwrap_or(0);
    let layer = file
        .objects
        .iter()
        .map(|object| object.layer.saturating_sub(1))
        .min()
        .unwrap_or(0);
    (frame.max(0), layer.max(0))
}

/// Where the imported objects go.
#[derive(Debug, Clone, Copy)]
pub struct ImportPlacement {
    /// Added to every object's first frame. ExEdit frames are 1-based on disk.
    pub frame_offset: i32,
    /// Added to every object's layer. ExEdit layers are 1-based on disk.
    pub layer_offset: i32,
    /// Upper bound on layers in the destination scene.
    pub maximum_layers: i32,
}

impl Default for ImportPlacement {
    fn default() -> Self {
        Self {
            frame_offset: 0,
            layer_offset: 0,
            maximum_layers: 512,
        }
    }
}

/// What an import did, for the status line and the user-facing summary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub objects: usize,
    /// Objects whose own filter was translated rather than preserved.
    pub translated: usize,
    /// Enabled custom objects and animation effects with stored script bodies.
    pub scripts: usize,
    /// Disabled scripts with bodies that can be re-enabled without reimporting.
    pub disabled_scripts: usize,
    /// Filters and objects preserved as disabled placeholders. This counts items, not
    /// objects: one translated object can carry several preserved filters.
    pub placeholders: usize,
    /// Resolved placeholders whose optional script descriptions exceeded the import budget.
    pub script_descriptions_omitted: usize,
    /// Human-readable notes about the import and preserved or approximated items.
    pub notes: Vec<String>,
}

impl ImportReport {
    fn record_script(&mut self, effect: &EffectDocument) {
        if effect.enabled {
            self.scripts += 1;
        } else {
            self.disabled_scripts += 1;
        }
    }

    /// One-line summary suitable for the status bar.
    pub fn summary(&self) -> String {
        let mut summary = format!(
            "Imported {} object(s): {} translated, {} enabled ExEdit script(s), {} disabled script(s), {} item(s) preserved",
            self.objects, self.translated, self.scripts, self.disabled_scripts, self.placeholders
        );
        if !self.notes.is_empty() {
            summary.push_str(&format!(", {} note(s)", self.notes.len()));
        }
        summary
    }

    /// Multi-line report for a dialog, limited to `max_notes` entries.
    ///
    /// A user who imports a project and sees a different picture needs to know why, and the
    /// status bar only has room for counts. The notes name each object or filter that was
    /// preserved rather than translated.
    pub fn details(&self, max_notes: usize) -> String {
        let mut lines = vec![self.summary()];
        if self.notes.is_empty() {
            return lines.join("\n");
        }
        lines.push(String::new());
        lines.extend(self.notes.iter().take(max_notes).cloned());
        if self.notes.len() > max_notes {
            lines.push(format!(
                "… and {} more",
                self.notes.len().saturating_sub(max_notes)
            ));
        }
        lines.join("\n")
    }
}

/// Clips produced by an import, in file order, plus what happened to each.
#[derive(Debug, Clone, Default)]
pub struct ImportOutcome {
    pub clips: Vec<ClipDocument>,
    pub report: ImportReport,
}

/// Plans an import of `file` into `scene`.
///
/// The caller supplies the first clip id to use; ids are allocated consecutively. Nothing is
/// applied to the document here, so the workspace can run the whole import as one reversible
/// transaction.
pub fn plan_import(
    file: &ExoFile,
    scene: &SceneDocument,
    document: &ProjectDocument,
    catalog: &EffectCatalog,
    first_clip_id: i32,
    placement: ImportPlacement,
) -> ImportOutcome {
    plan_import_with_scripts(
        file,
        scene,
        document,
        catalog,
        None,
        first_clip_id,
        placement,
    )
}

/// Plans an import, resolving script-backed placeholders against an AviUtl package's script
/// catalog.
///
/// A placeholder that names a script the catalog knows (`name=设定@uf_easing`) carries its
/// parameters with labels, ranges, and defaults, so the object settings panel shows what
/// the script's controls mean instead of `track0`. The catalog is optional: without one
/// the import behaves as before, and the report names the missing script the same way.
pub fn plan_import_with_scripts(
    file: &ExoFile,
    scene: &SceneDocument,
    document: &ProjectDocument,
    catalog: &EffectCatalog,
    scripts: Option<&ScriptCatalog>,
    first_clip_id: i32,
    placement: ImportPlacement,
) -> ImportOutcome {
    let mut outcome = ImportOutcome::default();
    let disabled_bytes = scripts.map_or(0, |catalog| disabled_script_allowance(file, catalog));
    let context = ImportContext {
        encoding: file.encoding,
        fps: file.header.fps(),
        scripts,
        motion_budget: MotionBudget::default(),
        motion_fallbacks: Cell::new(0),
        script_source_remaining: Cell::new(SCRIPT_SOURCE_BUDGET - disabled_bytes),
        disabled_source_remaining: Cell::new(disabled_bytes),
        script_metadata: ScriptMetadataBudget {
            remaining: Cell::new(SCRIPT_METADATA_BUDGET),
            omitted: Cell::new(0),
        },
    };
    let maximum_layer = placement.maximum_layers.clamp(1, 512) - 1;
    for (index, object) in file.objects.iter().enumerate() {
        let target = ObjectTarget {
            clip_id: first_clip_id.saturating_add(index as i32),
            placement,
            maximum_layer,
            // ExEdit exports the first section without `chain=1`, followed by its
            // contiguous continuation sections on the same layer.
            chained: object.chain
                || file.objects.get(index + 1).is_some_and(|next| {
                    next.chain
                        && next.layer == object.layer
                        && next.start == object.end.saturating_add(1)
                }),
        };
        let Some(clip) = translate_object(
            object,
            scene,
            catalog,
            target,
            &context,
            &mut outcome.report,
        ) else {
            continue;
        };
        outcome.report.objects += 1;
        outcome.clips.push(clip);
    }
    let mut warnings = Vec::new();
    warnings.extend(scripts.and_then(ScriptCatalog::discovery_warning));
    let omitted = context.script_metadata.omitted.get();
    outcome.report.script_descriptions_omitted = omitted;
    if omitted > 0 {
        warnings.push(format!(
            "ExEdit script descriptions omitted from {omitted} script-backed item(s) due to the import metadata limit; original values were kept"
        ));
    }
    let fallbacks = context.motion_fallbacks.get();
    if fallbacks > 0 {
        warnings.push(format!(
            "{fallbacks} ExEdit script motion(s) imported with fallback interpolation"
        ));
    }
    outcome.report.notes.splice(0..0, warnings);
    resolve_overlaps(document, scene.id, &mut outcome);
    outcome
}

/// ExEdit refuses to load an object file onto occupied positions, so an import that would
/// land on existing objects moves forward as a block instead of stacking on top of them.
fn resolve_overlaps(document: &ProjectDocument, scene_id: i32, outcome: &mut ImportOutcome) {
    let shift = crate::clip_insert::shift_past_existing(document, scene_id, &mut outcome.clips);
    if shift > 0 {
        outcome
            .report
            .notes
            .push(crate::clip_insert::shift_note(shift));
    }
}

/// Where one object goes.
struct ObjectTarget {
    clip_id: i32,
    placement: ImportPlacement,
    maximum_layer: i32,
    chained: bool,
}

fn translate_object(
    object: &ExoObject,
    scene: &SceneDocument,
    catalog: &EffectCatalog,
    target: ObjectTarget,
    import: &ImportContext<'_>,
    report: &mut ImportReport,
) -> Option<ClipDocument> {
    let ObjectTarget {
        clip_id,
        placement,
        maximum_layer,
        chained,
    } = target;
    let duration = object.duration().max(1);
    let context = FilterContext {
        import,
        duration,
        chained,
    };
    let start = object
        .start
        .saturating_sub(1)
        .saturating_add(placement.frame_offset)
        .max(0);
    let layer = object
        .layer
        .saturating_sub(1)
        .saturating_add(placement.layer_offset)
        .clamp(0, maximum_layer);
    // ExEdit's "filter object" has no media object of its own: the first filter is the
    // effect to apply to the layers below. Treating that first filter as an object type
    // dropped filters we can already translate, such as 放射ブラー. A filter mapping is
    // only attached to filters, never to a media object, so it identifies the object kind.
    if let Some(first) = object.filters.first()
        && filter_mapping(first.display_name()).is_some()
        && let Some(buffer) = catalog.find("frame_buffer")
    {
        let mut buffer_effect = effect_from_metadata(buffer);
        buffer_effect
            .params
            .insert("replaceBelow".to_owned(), Value::Bool(true));
        let mut effects = vec![buffer_effect];
        let effect_end = drawing_index(&object.filters).unwrap_or(object.filters.len());
        for filter in object.filters.iter().take(effect_end) {
            effects.push(translate_filter(filter, catalog, report, &context));
        }
        return Some(ClipDocument {
            id: clip_id,
            scene_id: scene.id,
            clip_type: "frame_buffer".to_owned(),
            start,
            duration,
            layer,
            clip_by_upper_object: object.clipping,
            group: None,
            params: Map::new(),
            audio_plugins: Vec::new(),
            effects,
            extra: preserved_clip_extras(object),
        });
    }
    // A standalone 基本効果 filter object transforms the composition below it. Its
    // 座標 / 拡大率 fields are the same units as our transform; a frame-buffer clip
    // captures the layers below and the transform then moves that capture. (The
    // per-object pivot form used inside a group control still goes through the
    // group filter path below.)
    if let Some(first) = object.filters.first()
        && let Some(transform) = basic_filter_transform(first, catalog, &context)
        && let Some(buffer) = catalog.find("frame_buffer")
    {
        let mut buffer_effect = effect_from_metadata(buffer);
        buffer_effect
            .params
            .insert("replaceBelow".to_owned(), Value::Bool(true));
        let mut effects = vec![buffer_effect, transform];
        let effect_end = drawing_index(&object.filters).unwrap_or(object.filters.len());
        let internal = |filter: &ExoFilter| {
            matches!(
                filter.display_name(),
                "上层物件缓存"
                    | "上層オブジェクトバッファ"
                    | "直前オブジェクト"
                    | "フレームバッファ"
            )
        };
        for filter in object.filters.iter().take(effect_end).skip(1) {
            if !internal(filter) {
                effects.push(translate_filter(filter, catalog, report, &context));
            }
        }
        report.translated += 1;
        return Some(ClipDocument {
            id: clip_id,
            scene_id: scene.id,
            clip_type: "frame_buffer".to_owned(),
            start,
            duration,
            layer,
            clip_by_upper_object: object.clipping,
            group: None,
            params: Map::new(),
            audio_plugins: Vec::new(),
            effects,
            extra: preserved_clip_extras(object),
        });
    }
    let Some(object_filter) = object.object_filter() else {
        report.placeholders += 1;
        report
            .notes
            .push(format!("object at frame {} has no filters", object.start));
        return None;
    };

    let display = object_filter.display_name();
    let mut effects = Vec::new();
    let object_placeholder = || context.placeholder(object_filter);
    let (clip_type, object_effect) = match figure_shape(object_filter, catalog, &context) {
        Some((clip_type, effect)) => {
            report.translated += 1;
            (clip_type, effect)
        }
        None if is_group_control_display(display) => {
            match build_group_control_effect(object_filter, catalog, &context) {
                Some(effect) => {
                    report.translated += 1;
                    ("GroupControl".to_owned(), effect)
                }
                None => {
                    report.placeholders += 1;
                    report.notes.push(format!(
                        "{display}: the GroupControl object has no usable layer range"
                    ));
                    (placeholder_type(display), object_placeholder())
                }
            }
        }
        None => match object_mapping(display) {
            Some(mapping) => match build_object_effect(object_filter, mapping, catalog, &context) {
                Some(effect) => {
                    report.translated += 1;
                    (mapping.object_id.to_owned(), effect)
                }
                None => {
                    report.placeholders += 1;
                    report.notes.push(format!(
                        "{display}: the {} object is not available",
                        mapping.object_id
                    ));
                    (placeholder_type(display), object_placeholder())
                }
            },
            None => match context.running_script(object_filter, "aviutl_script") {
                Ok(effect) => {
                    report.record_script(&effect);
                    ("aviutl_script".to_owned(), effect)
                }
                Err(note) => {
                    report.placeholders += 1;
                    report.notes.push(note);
                    (placeholder_type(display), object_placeholder())
                }
            },
        },
    };

    // ExEdit stores the drawing/transform filter last; everything between the object and it
    // is an effect in evaluation order.
    let filters = &object.filters;
    let drawing_index = drawing_index(filters);
    let effect_end = drawing_index.unwrap_or(filters.len());
    // ExEdit appends these itself; they carry no artist intent and translating them would add
    // a filter AviUtl never showed in the object's stack.
    let internal = |filter: &ExoFilter| {
        matches!(
            filter.display_name(),
            "上层物件缓存" | "上層オブジェクトバッファ" | "直前オブジェクト" | "フレームバッファ"
        )
    };
    for filter in filters.iter().take(effect_end).skip(1) {
        if !internal(filter) {
            effects.push(translate_filter(filter, catalog, report, &context));
        }
    }

    let transform_source = drawing_index.and_then(|index| filters.get(index));
    // An object without a drawing filter has no transform in AviUtl either; adding one here
    // would change the picture and add a filter the source file never had.
    let mut transform =
        transform_source.and_then(|filter| build_transform(filter, catalog, &context));
    if let Some(filter) = transform_source
        && filter.is_disabled()
        && let Some(effect) = transform.as_mut()
    {
        effect.enabled = false;
    }
    if let Some(transform) = transform {
        effects.insert(0, transform);
    }
    effects.push(object_effect);

    Some(ClipDocument {
        id: clip_id,
        scene_id: scene.id,
        clip_type,
        start,
        duration,
        layer,
        // ExEdit's `clipping` flag is the "上のオブジェクトでクリッピング" toggle. The
        // object file's `overlay` field is not that flag: ExEdit writes `overlay=1` for
        // every media or media-filter object, clipped or not. Treating it as clipping
        // pasted a mask over ordinary clips.
        clip_by_upper_object: object.clipping,
        group: None,
        params: Map::new(),
        audio_plugins: Vec::new(),
        effects,
        // Kept on the clip rather than in the stack: AviUtl's own filter list is the only
        // place these belong, and a clip whose effect stack grew an entry the file never had
        // would render differently.
        extra: preserved_clip_extras(object),
    })
}

/// Stores the ExEdit-only object state a clip has no field for.
///
/// `group`, `audio` and `chain` are placement and routing flags ExEdit writes on the
/// object section. Freya NLE has no equivalent yet, and dropping them on the floor would
/// throw away the only record of what the file said, so they ride along on the clip.
/// `camera` is kept unless it is the plain `0` every ordinary object carries. `clipping`
/// is the clip's `clip_by_upper_object`; `overlay` is only the marker ExEdit writes for
/// media and media-filter objects, so it is not stored.
fn preserved_clip_extras(object: &ExoObject) -> BTreeMap<String, Value> {
    let mut extras = BTreeMap::new();
    if let Some(group) = object.group {
        extras.insert("exoGroup".to_owned(), Value::from(group));
    }
    if object.audio {
        extras.insert("exoAudioObject".to_owned(), Value::Bool(true));
    }
    if object.chain {
        extras.insert("exoChain".to_owned(), Value::Bool(true));
    }
    if object.camera == Some(true) {
        extras.insert("exoCamera".to_owned(), Value::Bool(true));
    }
    extras
}

/// Translates ExEdit's 図形 object, which is a solid regular polygon.
///
/// Classic ExEdit hands the object's size to the rasteriser as the polygon's half-extent:
/// the vertex loops run from `-size` to `+size`, so a figure is `2 * 大小` across. A positive
/// `长宽比` shrinks the vertical axis by that percentage and a negative one shrinks the
/// horizontal axis, which maps onto our width and height.
fn figure_shape(
    filter: &ExoFilter,
    catalog: &EffectCatalog,
    context: &FilterContext<'_>,
) -> Option<(String, EffectDocument)> {
    if !crate::exo_mapping::FIGURE_ALIASES.contains(&filter.display_name()) {
        return None;
    }
    let kind = filter.named_integer("type").unwrap_or(1);
    let mapping = crate::exo_mapping::figure_mapping(kind);
    let metadata = catalog.find(mapping.object_id)?;
    let mut effect = effect_from_metadata(metadata);
    let size_track = filter
        .named_track("大小")
        .or_else(|| filter.named_track("サイズ"))
        .or_else(|| filter.track(0))
        .unwrap_or_else(|| TrackValue::constant(30.0));
    let aspect = filter
        .named_track("长宽比")
        .or_else(|| filter.named_track("縦横比"))
        .or_else(|| filter.track(1))
        .map_or(0.0, |track| track.start);
    let (width, height) = if aspect >= 0.0 {
        (2.0, 2.0 * (1.0 - aspect / 100.0).max(0.0))
    } else {
        (2.0 * (1.0 + aspect / 100.0).max(0.0), 2.0)
    };
    // A size motion drives both extents; evaluate once in ExEdit units and keep the aspect.
    let motion = context.motion(&size_track, true);
    write_track(
        &mut effect,
        "sizeW",
        &size_track,
        &motion,
        context.duration,
        |size| size * width,
    );
    write_track(
        &mut effect,
        "sizeH",
        &size_track,
        &motion,
        context.duration,
        |size| size * height,
    );
    effect
        .params
        .insert("sides".to_owned(), Value::from(mapping.sides));
    if let Some(shape_type) = mapping.shape_type {
        effect
            .params
            .insert("shapeType".to_owned(), Value::from(shape_type));
    }
    if let Some(color) = filter.color("color") {
        effect
            .params
            .insert("color".to_owned(), Value::from(format!("#{color:06x}")));
    }
    // `線幅` is stored at the same hundredths scale as the other figure tracks.
    if let Some(line_width) = filter
        .named_track("线宽")
        .or_else(|| filter.named_track("ライン幅"))
        .or_else(|| filter.track(2))
        .map(|track| track.start / 100.0)
        && line_width > 0.0
    {
        effect
            .params
            .insert("strokeWidth".to_owned(), number(line_width));
        if let Some(color) = filter.color("color") {
            effect.params.insert(
                "strokeColor".to_owned(),
                Value::from(format!("#{color:06x}")),
            );
        }
    }
    capture_source_entries(&mut effect, filter);
    effect.enabled = !filter.is_disabled();
    apply_metadata_defaults(&mut effect, metadata);
    Some((mapping.object_id.to_owned(), effect))
}

const BASIC_POSITION_TRACKS: &[TrackMapping] = &[
    TrackMapping {
        keys: &["X", "x"],
        param: "x",
        scale: 1.0,
        offset: 0.0,
    },
    TrackMapping {
        keys: &["Y", "y"],
        param: "y",
        scale: 1.0,
        offset: 0.0,
    },
    TrackMapping {
        keys: &["Z", "z"],
        param: "z",
        scale: 1.0,
        offset: 0.0,
    },
];

/// Builds the transform for a standalone 基本効果 座標 filter object. 拡大率 goes
/// through the ordinary filter mapping as `exo_zoom`, so its separate X/Y axis
/// tracks (and animations) survive too.
fn basic_filter_transform(
    filter: &ExoFilter,
    catalog: &EffectCatalog,
    context: &FilterContext<'_>,
) -> Option<EffectDocument> {
    let mappings = match filter.display_name() {
        "座標" => BASIC_POSITION_TRACKS,
        _ => return None,
    };
    let metadata = catalog.find("transform")?;
    let mut transform = effect_from_metadata(metadata);
    for mapping in mappings {
        apply_track(&mut transform, filter, mapping, context, true);
    }
    capture_source_entries(&mut transform, filter);
    transform.enabled = !filter.is_disabled();
    apply_metadata_defaults(&mut transform, metadata);
    Some(transform)
}

fn is_group_control_display(display: &str) -> bool {
    matches!(
        display,
        "グループ制御" | "组控制" | "群组控制" | "群組控制" | "Group control"
    )
}

/// The trackbar layout of ExEdit's classic グループ制御 filter.
const GROUP_CONTROL_TRACKS: &[TrackMapping] = &[
    TrackMapping {
        keys: &["X", "x"],
        param: "x",
        scale: 1.0,
        offset: 0.0,
    },
    TrackMapping {
        keys: &["Y", "y"],
        param: "y",
        scale: 1.0,
        offset: 0.0,
    },
    TrackMapping {
        keys: &["Z", "z"],
        param: "z",
        scale: 1.0,
        offset: 0.0,
    },
    TrackMapping {
        keys: &["拡大率", "缩放率", "scale"],
        param: "scale",
        scale: 1.0,
        offset: 0.0,
    },
    TrackMapping {
        keys: &["X軸回転", "X轴旋转", "rotationX"],
        param: "rotationX",
        scale: 1.0,
        offset: 0.0,
    },
    TrackMapping {
        keys: &["Y軸回転", "Y轴旋转", "rotationY"],
        param: "rotationY",
        scale: 1.0,
        offset: 0.0,
    },
    TrackMapping {
        keys: &["Z軸回転", "Z轴旋转", "rotationZ"],
        param: "rotationZ",
        scale: 1.0,
        offset: 0.0,
    },
];

/// Reads 対象レイヤー数 from the object file key or the project's extension block.
///
/// ExEdit writes `range=` in an object file. AviUtl's `.aup` stores the same field
/// as the first little-endian i32 of the filter extension data; the checked-in
/// project sample reads back 1, one layer below its layer-2 object.
fn group_control_layer_count(filter: &ExoFilter) -> Option<i32> {
    if let Some(range) = filter.named_integer("range") {
        return Some(range);
    }
    let ext = filter.hex_payload("_exdata")?;
    let bytes: [u8; 4] = ext.get(0..4)?.try_into().ok()?;
    Some(i32::from_le_bytes(bytes))
}

fn build_group_control_effect(
    filter: &ExoFilter,
    catalog: &EffectCatalog,
    context: &FilterContext<'_>,
) -> Option<EffectDocument> {
    let metadata = catalog.find("GroupControl")?;
    let range = group_control_layer_count(filter)?.max(1);
    let mut effect = effect_from_metadata(metadata);
    for mapping in GROUP_CONTROL_TRACKS {
        apply_track(&mut effect, filter, mapping, context, true);
    }
    effect
        .params
        .insert("layerCount".to_owned(), Value::from(range));
    if let Some(inherits) = filter.named_flag("上位グループ制御の影響を受ける") {
        effect
            .params
            .insert("inheritsUpper".to_owned(), Value::Bool(inherits));
    }
    if let Some(same_group) = filter.named_flag("同じグループのオブジェクトを対象にする")
    {
        effect
            .params
            .insert("sameGroupOnly".to_owned(), Value::Bool(same_group));
    }
    capture_source_entries(&mut effect, filter);
    effect.enabled = !filter.is_disabled();
    apply_metadata_defaults(&mut effect, metadata);
    Some(effect)
}

/// A clip type that no renderer claims, so an untranslated object draws nothing and the
/// effect stack still explains what it was.
fn placeholder_type(display: &str) -> String {
    format!("exo.{display}")
}

/// Builds an effect document from catalogue metadata, the same way new objects start life.
pub(crate) fn effect_from_metadata(metadata: &EffectMetadata) -> EffectDocument {
    EffectDocument {
        id: metadata.id.clone(),
        name: metadata.name.clone(),
        enabled: true,
        params: metadata.params.clone(),
        keyframes: None,
        extra: BTreeMap::new(),
    }
}

fn build_object_effect(
    filter: &ExoFilter,
    mapping: &ObjectMapping,
    catalog: &EffectCatalog,
    context: &FilterContext<'_>,
) -> Option<EffectDocument> {
    let metadata = catalog.find(mapping.object_id)?;
    let mut effect = effect_from_metadata(metadata);
    apply_mappings(
        &mut effect,
        filter,
        mapping.tracks,
        mapping.colors,
        mapping.integers,
        mapping.flags,
        context,
    );
    capture_source_entries(&mut effect, filter);
    effect.enabled = !filter.is_disabled();
    if mapping.object_id == "text" {
        if let Some(text) = filter.utf16_text("text") {
            effect.params.insert("text".to_owned(), Value::from(text));
        }
        // ExEdit writes the text spacing as the byte it stores, so a negative spacing
        // arrives as 252 and has to come back as -4 before it reaches the layout.
        for (key, param) in [("spacing_x", "letterSpacing"), ("spacing_y", "lineSpacing")] {
            if let Some(value) = filter.named_integer(key) {
                let signed = match value {
                    128..=255 => value - 256,
                    _ => value,
                };
                effect
                    .params
                    .insert(param.to_owned(), Value::from(signed as f64));
            }
        }
        if let Some(font) = filter.value("font").filter(|font| !font.is_empty()) {
            effect
                .params
                .insert("fontFamily".to_owned(), Value::from(font.to_owned()));
        }
        apply_text_alignment(&mut effect, filter);
        // `color2` is the decoration colour every text object carries, including a plain one
        // that never shows it. Whether it is drawn is decided by `type`: 0 標準文字, 1/2
        // 影付き文字, 3/4 縁取り文字. Enabling the outline whenever the colour was present gave
        // every imported plain text a black 2-px outline, so the import changed the picture.
        // The shadow styles have no counterpart here; `exo_type` keeps the original.
        if matches!(filter.named_integer("type"), Some(3 | 4)) && filter.color("color2").is_some() {
            effect
                .params
                .insert("outlineEnabled".to_owned(), Value::Bool(true));
            if !effect.params.contains_key("outlineWidth") {
                effect
                    .params
                    .insert("outlineWidth".to_owned(), Value::from(2.0));
            }
        }
    }
    if mapping.media_path {
        match filter
            .hex_payload("_exdata")
            .and_then(|blob| extract_media_path(&blob, context.import.encoding))
        {
            Some(path) => {
                let key = if mapping.object_id == "audio" {
                    "source"
                } else {
                    "path"
                };
                // Keep the imported path as provenance alongside the original ExEdit payload.
                effect
                    .params
                    .insert("exoPath".to_owned(), Value::from(path.clone()));
                effect.params.insert(key.to_owned(), Value::from(path));
            }
            None => {
                return Some(effect);
            }
        }
    }
    apply_metadata_defaults(&mut effect, metadata);
    Some(effect)
}

fn build_transform(
    filter: &ExoFilter,
    catalog: &EffectCatalog,
    context: &FilterContext<'_>,
) -> Option<EffectDocument> {
    let metadata = catalog.find("transform")?;
    let mut effect = effect_from_metadata(metadata);
    for mapping in DRAWING_TRACKS {
        apply_track(
            &mut effect,
            filter,
            mapping,
            context,
            !matches!(mapping.param, "x" | "y" | "z"),
        );
    }
    capture_source_entries(&mut effect, filter);
    if let Some(blend) = filter
        .named_integer("blend")
        .and_then(|index| usize::try_from(index).ok())
        .and_then(|index| BLEND_MODES.get(index))
    {
        effect
            .params
            .insert("blendMode".to_owned(), Value::from(*blend));
    }
    apply_metadata_defaults(&mut effect, metadata);
    Some(effect)
}

fn translate_filter(
    filter: &ExoFilter,
    catalog: &EffectCatalog,
    report: &mut ImportReport,
    context: &FilterContext<'_>,
) -> EffectDocument {
    let display = filter.display_name();
    let Some(mapping): Option<&FilterMapping> = filter_mapping(display) else {
        return match context.running_script(filter, "aviutl_anm_script") {
            Ok(effect) => {
                report.record_script(&effect);
                effect
            }
            Err(note) => {
                report.placeholders += 1;
                report.notes.push(note);
                context.placeholder(filter)
            }
        };
    };
    let Some(metadata) = catalog.find(mapping.effect_id) else {
        report.placeholders += 1;
        report.notes.push(format!(
            "{display}: the {} effect is not available",
            mapping.effect_id
        ));
        return context.placeholder(filter);
    };
    if mapping.effect_id == "exo_ripple" && ripple_uses_advanced_mode(filter) {
        report.placeholders += 1;
        report.notes.push(format!(
            "{display}: 波紋数/波紋間隔/増幅減衰回数 settings are not translated yet, preserved as a disabled placeholder"
        ));
        return context.placeholder(filter);
    }
    let mut effect = effect_from_metadata(metadata);
    apply_mappings(
        &mut effect,
        filter,
        mapping.tracks,
        mapping.colors,
        mapping.integers,
        mapping.flags,
        context,
    );
    if mapping.effect_id == "exo_color_shift" && filter.named_integer("type").is_none() {
        // AviUtl's project stores the type variant in the filter extension data;
        // an object file exports it as `type=`.
        if let Some(ext) = filter.hex_payload("_exdata")
            && let Some(bytes) = ext.get(..4)
            && let Ok(bytes) = <[u8; 4]>::try_from(bytes)
        {
            effect.params.insert(
                "shiftType".to_owned(),
                Value::from(i32::from_le_bytes(bytes) as f64),
            );
        }
    }
    capture_source_entries(&mut effect, filter);
    effect.enabled = !filter.is_disabled();
    apply_metadata_defaults(&mut effect, metadata);
    report.translated += 1;
    effect
}

/// Base-mode ripple only. The advanced fields (multiple waves, their interval and
/// amplitude ramp) are stored in the 12-byte extension block by a project and as
/// num/interval/add in an object file; do not silently drop them.
fn ripple_uses_advanced_mode(filter: &ExoFilter) -> bool {
    filter.named_flag("詳細設定").unwrap_or(false)
        || ["num", "interval", "add"]
            .iter()
            .any(|key| filter.named_integer(key).is_some_and(|value| value != 0))
        || filter
            .hex_payload("_exdata")
            .is_some_and(|ext| ext.iter().take(12).any(|byte| *byte != 0))
}

/// Explains why something was preserved, naming the script when there is one.
///
/// Most preserved entries are script-backed effects. Naming the script turns an opaque
/// "placeholder" into something the user can act on: the script is a file in AviUtl's
/// `script` folder, and knowing which one is missing is the difference between a usable note
/// and a shrug.
fn placeholder_note(display: &str, script: Option<&str>) -> String {
    match script.filter(|script| !script.is_empty()) {
        Some(script) => format!(
            "{display}: needs the ExEdit script {script}, preserved as a disabled placeholder"
        ),
        None if matches!(display, "グループ制御" | "组控制" | "群组控制") => {
            format!(
                "{display}: built-in ExEdit object; not imported yet, its filters stay as disabled placeholders"
            )
        }
        None if matches!(display, "カメラ制御" | "摄像机控制" | "摄影机控制") => {
            format!(
                "{display}: built-in ExEdit object; not imported yet, its filters stay as disabled placeholders"
            )
        }
        None if UNTRANSLATED_BUILTIN_EFFECTS.contains(&display) => {
            format!(
                "{display}: built-in ExEdit effect; not translated yet, kept as a disabled placeholder"
            )
        }
        None => {
            format!("{display}: no Freya NLE equivalent, preserved as a disabled placeholder")
        }
    }
}

/// ExEdit's own filters whose parameter model this build cannot translate yet.
///
/// The wording keeps them distinct from filters with no Freya counterpart at
/// all: the catalogue or the renderer may already have a capable effect, but
/// guessing the units would change the picture.
const UNTRANSLATED_BUILTIN_EFFECTS: &[&str] = &[
    "波紋",
    "ワイプ",
    "カラーキー",
    "ライト",
    "マスク",
    "モーションブラー",
    "ディスプレイスメントマップ",
    "オフスクリーン描画",
    "特定色域変換",
    "拡張色設定",
    "反転",
    "座標",
    "拡大率",
    "回転",
    "透明度",
];

/// Preserves an object or filter this build cannot translate.
///
/// `script_parameters` carries the resolved entry's labels, ranges, and defaults as
/// `exoScriptParams`. The raw `track0` values stay under `exoTracks`, independent of
/// whether the optional descriptions were available or fit the import budget.
fn placeholder_effect(filter: &ExoFilter, script_parameters: Option<Value>) -> EffectDocument {
    let display = filter.display_name();
    let mut params = Map::new();
    params.insert("exoDisplayName".to_owned(), Value::from(display));
    if let Some(script) = filter.script_name() {
        params.insert("exoScript".to_owned(), Value::from(script));
    }
    if let Some(parameter) = filter.script_parameter() {
        params.insert("exoScriptParameter".to_owned(), Value::from(parameter));
    }
    if let Some(described) = script_parameters {
        params.insert("exoScriptParams".to_owned(), described);
    }
    let tracks = filter
        .entries
        .iter()
        .filter(|(key, _)| key.starts_with("track"))
        .map(|(key, value)| (key.clone(), Value::from(value.clone())))
        .collect::<Map<_, _>>();
    if !tracks.is_empty() {
        params.insert("exoTracks".to_owned(), Value::Object(tracks));
    }
    let checks = filter
        .entries
        .iter()
        .filter(|(key, _)| key.starts_with("check"))
        .map(|(key, value)| (key.clone(), Value::from(value.clone())))
        .collect::<Map<_, _>>();
    if !checks.is_empty() {
        params.insert("exoChecks".to_owned(), Value::Object(checks));
    }
    if let Some(exdata) = filter.hex_payload("_exdata") {
        params.insert("exoExdata".to_owned(), Value::from(hex_encode(&exdata)));
    }
    // The placeholder itself is always disabled so it never changes the picture. The file
    // may also have had its own filter switched off, and that is a separate fact worth
    // keeping.
    if filter.is_disabled() {
        params.insert("exoDisabled".to_owned(), Value::Bool(true));
    }
    for (key, value) in &filter.entries {
        // `name` and `param` are also kept verbatim: script_name and script_parameter
        // above only store their non-empty forms, and an empty `name=` still has to come
        // back out.
        let is_structurally_known =
            key.starts_with("track") || matches!(key.as_str(), "_name" | "_exdata" | "_disable");
        if !is_structurally_known {
            params.insert(format!("exo_{key}"), Value::from(value.clone()));
        }
    }
    EffectDocument {
        id: PLACEHOLDER_ID.to_owned(),
        name: if display.is_empty() {
            "AviUtl object".to_owned()
        } else {
            display.to_owned()
        },
        enabled: false,
        params,
        keyframes: None,
        extra: BTreeMap::new(),
    }
}

#[derive(Debug)]
struct ScriptMetadataBudget {
    remaining: Cell<usize>,
    omitted: Cell<usize>,
}

impl ScriptMetadataBudget {
    fn describe(&self, entry: &ScriptEntry) -> Option<Value> {
        if !entry.has_parameters() {
            return None;
        }
        if let Some(remaining) = self.charge(entry) {
            self.remaining.set(remaining);
            Some(describe_script_parameters(entry))
        } else {
            // Stop checking sizes once exhausted, even if the same large entry recurs.
            self.remaining.set(0);
            self.omitted.set(self.omitted.get() + 1);
            None
        }
    }

    fn charge(&self, entry: &ScriptEntry) -> Option<usize> {
        let controls = entry.tracks.len()
            + entry.checks.len()
            + entry.dialog.len()
            + usize::from(entry.color.is_some())
            + usize::from(entry.file)
            + usize::from(entry.param.is_some());
        // Allow for object/key overhead and up to six JSON bytes per source byte
        // (escaped control characters). Check before cloning strings or building Values.
        let remaining = self.remaining.get().checked_sub(512 * controls)?;
        entry
            .tracks
            .iter()
            .map(|track| track.lua_name.len() + track.label.len() + track.zero_label.len())
            .chain(
                entry
                    .checks
                    .iter()
                    .map(|check| check.lua_name.len() + check.label.len()),
            )
            .chain(
                entry
                    .dialog
                    .iter()
                    .map(|param| param.lua_name.len() + param.label.len() + param.default.len()),
            )
            .chain(entry.param.iter().map(String::len))
            .try_fold(remaining, |remaining, len| remaining.checked_sub(6 * len))
    }
}

/// Classic --color, --file and --param are alternatives to --dialog.
/// Re-emit typed values, not arbitrary source from a path or colour.
fn single_control_values(entry: &ScriptEntry, filter: &ExoFilter) -> Option<String> {
    if let Some(default) = entry.color {
        let stored = filter.script_parameter().and_then(|block| {
            let pairs = parse_dialog_values(block);
            let value = pairs.get("color").map_or(block, String::as_str).trim();
            let value = value.trim_matches(['\'', '"']);
            if let Some(hex) = value
                .strip_prefix("0x")
                .or_else(|| value.strip_prefix("0X"))
            {
                u32::from_str_radix(hex, 16).ok()
            } else {
                value.parse().ok()
            }
        });
        let color = stored.or_else(|| filter.color("color")).unwrap_or(default);
        return Some(format!("color=0x{color:06x}"));
    }
    if entry.file {
        if let Some(block) = filter.script_parameter() {
            let pairs = parse_dialog_values(block);
            let value = pairs.get("file").map_or(block, String::as_str).trim();
            if value.starts_with(['\'', '"', '[']) && is_dialog_literal(value) {
                return Some(format!("file={value}"));
            }
            if !pairs.contains_key("file") {
                return Some(format!("file={}", Value::from(block)));
            }
        }
        return filter
            .value("file")
            .map(|path| format!("file={}", Value::from(path)));
    }
    let mut params = parse_dialog_values(entry.param.as_deref()?);
    if let Some(block) = filter.script_parameter() {
        params.extend(parse_dialog_values(block));
    }
    let items = params
        .into_iter()
        .filter_map(|(name, value)| {
            if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return None;
            }
            Some(format!("{name}={}", literal_default(&value)?))
        })
        .collect::<Vec<_>>();
    (!items.is_empty()).then(|| items.join(";\n"))
}

/// Composes the parameter block an ExEdit object carries: every dialog
/// variable with the value the object file stored, or the entry's declared default
/// when it stored none. ExEdit sets these as globals before the script runs.
///
/// Only literal defaults apply, including nested Lua tables. Calls and computed
/// expressions are not defaults; an explicit stored value takes precedence.
pub fn compose_dialog(entry: &ScriptEntry, filter: &ExoFilter) -> Option<String> {
    if entry.dialog.is_empty() {
        return single_control_values(entry, filter);
    }
    let stored = filter
        .script_parameter()
        .map(parse_dialog_values)
        .unwrap_or_default();
    let mut items = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for dialog in &entry.dialog {
        if dialog.lua_name.is_empty() || !seen.insert(dialog.lua_name.clone()) {
            continue;
        }
        let value = stored
            .get(&dialog.lua_name)
            .cloned()
            .or_else(|| literal_default(&dialog.default));
        if let Some(value) = value {
            items.push(format!("{}={}", dialog.lua_name, value));
        }
    }
    // Values the file stored for names the entry does not declare still reach the
    // script; ExEdit sets the whole stored block, not just the declared part.
    for (name, value) in &stored {
        if !seen.insert(name.clone()) {
            continue;
        }
        items.push(format!("{name}={value}"));
    }
    // A trailing Lua line comment must end before the next assignment.
    (!items.is_empty()).then(|| items.join(";\n"))
}

/// Splits a stored dialog block into its name/value pairs.
///
/// A stored name may carry the `local` keyword ExEdit writes for checkbox defaults
/// (`local P_VIEW=0`); the entry declares the variable as `P_VIEW`, so the keyword
/// is stripped for the match rather than leaving the stored value unreachable.
fn parse_dialog_values(block: &str) -> BTreeMap<String, String> {
    dialog_items(block)
        .filter_map(|item| item.split_once('='))
        .map(|(name, value)| {
            let name = name
                .trim()
                .strip_prefix("local ")
                .unwrap_or_else(|| name.trim());
            (name.to_owned(), value.trim().to_owned())
        })
        .collect()
}

/// The literal form of a dialog default, kept as ExEdit would store it.
fn literal_default(default: &str) -> Option<String> {
    let trimmed = default.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Numbers and colours keep their written form; booleans normalize.
    if trimmed.eq_ignore_ascii_case("nil") {
        return Some("nil".to_owned());
    }
    if trimmed.eq_ignore_ascii_case("true") || trimmed.eq_ignore_ascii_case("false") {
        return Some(trimmed.to_ascii_lowercase());
    }
    if trimmed
        .strip_prefix("0x")
        .is_some_and(|hex| !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return Some(trimmed.to_owned());
    }
    if trimmed.parse::<f64>().is_ok() {
        return Some(trimmed.to_owned());
    }
    if trimmed.starts_with(['{', '\'', '"', '[']) && is_dialog_literal(trimmed) {
        return Some(trimmed.to_owned());
    }
    if trimmed
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
        && !trimmed.chars().all(|c| c == '.')
    {
        // The accepted bare alphabet excludes escapes and quote characters.
        return Some(format!("\"{trimmed}\""));
    }
    None
}

/// Serializes a script entry's parameter model for the placeholder's `exoScriptParams`.
///
/// Every control carries its Lua name (how the object file stores the value), its label,
/// and everything the settings panel needs to present it: minimum, maximum, default, step,
/// and for dialog items the widget kind and default expression. The slider multiplier
/// is metadata, not a conversion of the stored value.
fn describe_script_parameters(entry: &ScriptEntry) -> Value {
    let mut controls = Vec::new();
    for track in &entry.tracks {
        let mut control = Map::new();
        control.insert("name".to_owned(), Value::from(track.lua_name.clone()));
        control.insert("label".to_owned(), Value::from(track.label.clone()));
        control.insert("min".to_owned(), number(track.min));
        control.insert("max".to_owned(), number(track.max));
        control.insert("default".to_owned(), number(track.default));
        control.insert("step".to_owned(), number(track.step));
        if !track.zero_label.is_empty() {
            control.insert(
                "zeroLabel".to_owned(),
                Value::from(track.zero_label.clone()),
            );
        }
        if track.scale != 1.0 {
            control.insert("scale".to_owned(), number(track.scale));
        }
        controls.push(Value::Object(control));
    }
    for check in &entry.checks {
        let mut control = Map::new();
        control.insert("name".to_owned(), Value::from(check.lua_name.clone()));
        control.insert("label".to_owned(), Value::from(check.label.clone()));
        control.insert("kind".to_owned(), Value::from("check"));
        control.insert("default".to_owned(), Value::Bool(check.default));
        controls.push(Value::Object(control));
    }
    for dialog in &entry.dialog {
        let mut control = Map::new();
        control.insert("name".to_owned(), Value::from(dialog.lua_name.clone()));
        control.insert("label".to_owned(), Value::from(dialog.label.clone()));
        control.insert(
            "kind".to_owned(),
            Value::from(match dialog.kind {
                DialogKind::Value => "value",
                DialogKind::Check => "check",
                DialogKind::Color => "color",
                DialogKind::Figure => "figure",
            }),
        );
        control.insert("default".to_owned(), Value::from(dialog.default.clone()));
        controls.push(Value::Object(control));
    }
    if let Some(color) = entry.color {
        let mut control = Map::new();
        control.insert("name".to_owned(), Value::from("color"));
        control.insert("kind".to_owned(), Value::from("color"));
        control.insert("default".to_owned(), Value::from(format!("#{color:06x}")));
        controls.push(Value::Object(control));
    }
    if entry.file {
        let mut control = Map::new();
        control.insert("name".to_owned(), Value::from("file"));
        control.insert("kind".to_owned(), Value::from("file"));
        controls.push(Value::Object(control));
    }
    if let Some(param) = &entry.param {
        let mut control = Map::new();
        control.insert("name".to_owned(), Value::from("param"));
        control.insert("kind".to_owned(), Value::from("param"));
        control.insert("default".to_owned(), Value::from(param.clone()));
        controls.push(Value::Object(control));
    }
    Value::Array(controls)
}

/// Keeps every source key on a translated effect.
///
/// ExEdit filters carry keys this build does not interpret - positional `type`/`filter`
/// markers, script parameters, text-object toggles such as `autoadjust`, and the original
/// disabled flag. They are stored verbatim under an `exo_` prefix so nothing the file said is
/// silently dropped, without teaching the mapper about each one.
fn capture_source_entries(effect: &mut EffectDocument, filter: &ExoFilter) {
    for (key, value) in &filter.entries {
        if matches!(key.as_str(), "_name" | "_disable" | "_exdata") {
            continue;
        }
        effect
            .params
            .insert(format!("exo_{key}"), Value::from(value.clone()));
    }
    if let Some(exdata) = filter.hex_payload("_exdata") {
        effect
            .params
            .insert("exoExdata".to_owned(), Value::from(hex_encode(&exdata)));
    }
}

fn script_source<'a>(
    scripts: &'a ScriptCatalog,
    filter: &ExoFilter,
    id: &str,
) -> Option<(&'a ScriptEntry, &'a str, &'a std::path::Path)> {
    match (id, filter.display_name()) {
        ("aviutl_script", "カスタムオブジェクト" | "自定义物件" | "自訂物件") => {
            scripts.object_script(filter)
        }
        ("aviutl_anm_script", "アニメーション効果" | "动画效果" | "動畫效果") => {
            scripts.animation_script(filter)
        }
        _ => None,
    }
}

fn drawing_index(filters: &[ExoFilter]) -> Option<usize> {
    filters
        .iter()
        .rposition(|filter| is_drawing_filter(filter.display_name()))
}

/// Reserve the enabled bodies in import order without copying source or changing
/// the order in which metadata, motion and diagnostics are produced.
fn disabled_script_allowance(file: &ExoFile, scripts: &ScriptCatalog) -> usize {
    let mut free = SCRIPT_SOURCE_BUDGET;
    for object in &file.objects {
        let end = drawing_index(&object.filters).unwrap_or(object.filters.len());
        for (index, filter) in object.filters.iter().take(end).enumerate() {
            let id = if index == 0 {
                "aviutl_script"
            } else {
                "aviutl_anm_script"
            };
            if !filter.is_disabled()
                && let Some((_, body, _)) = script_source(scripts, filter, id)
                && body.len() <= MAX_SCRIPT_BODY_BYTES.min(free)
            {
                free -= body.len();
            }
        }
    }
    free
}

struct ImportContext<'a> {
    encoding: TextEncoding,
    fps: f64,
    scripts: Option<&'a ScriptCatalog>,
    motion_budget: MotionBudget,
    motion_fallbacks: Cell<usize>,
    script_source_remaining: Cell<usize>,
    disabled_source_remaining: Cell<usize>,
    script_metadata: ScriptMetadataBudget,
}

struct FilterContext<'a> {
    duration: i32,
    chained: bool,
    import: &'a ImportContext<'a>,
}

impl FilterContext<'_> {
    fn placeholder(&self, filter: &ExoFilter) -> EffectDocument {
        let description = self
            .import
            .scripts
            .and_then(|scripts| scripts.resolve_filter(filter))
            .and_then(|entry| self.import.script_metadata.describe(entry));
        placeholder_effect(filter, description)
    }

    /// Keep an unresolved or over-budget entry inspectable, with the actual reason.
    fn running_script(&self, filter: &ExoFilter, id: &str) -> Result<EffectDocument, String> {
        let display = filter.display_name();
        let missing = || placeholder_note(display, filter.script_name());
        let scripts = self.import.scripts.ok_or_else(missing)?;
        let (entry, body, directory) = script_source(scripts, filter, id).ok_or_else(missing)?;
        let rejected = |reason: &str| {
            format!(
                "{display}: ExEdit script {} {reason}, preserved as a disabled placeholder",
                filter.script_name().unwrap_or_default()
            )
        };
        if body.len() > MAX_SCRIPT_BODY_BYTES {
            return Err(rejected(&format!(
                "exceeds the {MAX_SCRIPT_BODY_BYTES}-byte script body limit"
            )));
        }
        let allowance = if filter.is_disabled() {
            &self.import.disabled_source_remaining
        } else {
            &self.import.script_source_remaining
        };
        let remaining = allowance
            .get()
            .checked_sub(body.len())
            .ok_or_else(|| rejected("exceeds the aggregate script source budget"))?;
        allowance.set(remaining);
        let mut effect = placeholder_effect(filter, self.import.script_metadata.describe(entry));
        effect.id = id.to_owned();
        effect.enabled = !filter.is_disabled();
        let params = &mut effect.params;
        params.insert("scriptBody".to_owned(), Value::from(body));
        if let Some(dialog) = compose_dialog(entry, filter) {
            params.insert("scriptDialog".to_owned(), Value::from(dialog));
        }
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
        if let Some(code_page) = scripts
            .classic_encoding()
            .and_then(TextEncoding::legacy_code_page)
        {
            params.insert("scriptModuleCodePage".to_owned(), Value::from(code_page));
        }
        // Descriptions are optional. The editable defaults must survive even when
        // their labels and ranges no longer fit the metadata budget.
        for track in &entry.tracks {
            if track.lua_name.starts_with("track") {
                params.insert(track.lua_name.clone(), number(track.default));
            }
        }
        for check in &entry.checks {
            if check.lua_name.starts_with("check") {
                params.insert(check.lua_name.clone(), Value::Bool(check.default));
            }
        }
        for (key, value) in &filter.entries {
            if key.starts_with("track")
                && let Some(track) = TrackValue::parse(value)
            {
                let motion = self.motion(&track, true);
                write_track(
                    &mut effect,
                    key,
                    &track,
                    &motion,
                    self.duration,
                    std::convert::identity,
                );
            } else if key.starts_with("check")
                && let Some(flag) = ExoFilter::parse_check(value)
            {
                effect.params.insert(key.clone(), Value::Bool(flag));
            }
        }
        Ok(effect)
    }

    fn motion(&self, track: &TrackValue, scalar: bool) -> ImportedMotion {
        let (Some(end), Some(motion)) = (track.end, track.motion.as_deref()) else {
            return ImportedMotion::Native("linear");
        };
        let parsed = MotionName::parse(motion);
        let native = interpolation_for(parsed, track.motion_parameter);
        let Some(stem) = parsed
            .stem
            .filter(|stem| !stem.eq_ignore_ascii_case("builtin"))
        else {
            return ImportedMotion::Native(native);
        };
        // The uf_easing table is a useful built-in fallback, but not every variant uses
        // its parameter as a curve ID. Some Lua formulas also differ from Freya's.
        let equivalent = parsed
            .uf_easing_id(track.motion_parameter)
            .is_some_and(|id| !matches!(id, 22..=25 | 30..=41));
        if !self.chained && equivalent {
            return ImportedMotion::Native(native);
        }
        if !self.chained
            && let Some(scripts) = self.import.scripts
            && let Some((entry, body, directory)) = scripts.motion(parsed.label, stem)
        {
            let param = track
                .motion_parameter
                .map(f64::from)
                .or_else(|| entry.param.as_deref()?.parse::<i32>().ok().map(f64::from));
            let context = MotionContext {
                module_dir: Some(directory),
                module_root: scripts.module_root(),
                module_encoding: scripts.classic_encoding(),
                param,
                start: track.start,
                end,
                duration: self.duration,
                fps: self.import.fps,
                scalar,
            };
            if let Ok(samples) = evaluate_motion(body, &context, &self.import.motion_budget) {
                return ImportedMotion::Sampled(samples);
            }
        }
        self.import
            .motion_fallbacks
            .set(self.import.motion_fallbacks.get() + 1);
        ImportedMotion::Native(native)
    }
}

enum ImportedMotion {
    Native(&'static str),
    Sampled(Vec<MotionSample>),
}

fn apply_mappings(
    effect: &mut EffectDocument,
    filter: &ExoFilter,
    tracks: &[TrackMapping],
    colors: &[crate::exo_mapping::ColorMapping],
    integers: &[crate::exo_mapping::IntegerMapping],
    flags: &[(&[&str], &str)],
    context: &FilterContext<'_>,
) {
    for mapping in tracks {
        apply_track(effect, filter, mapping, context, true);
    }
    for mapping in colors {
        if let Some(color) = mapping.keys.iter().find_map(|key| filter.color(key)) {
            effect.params.insert(
                mapping.param.to_owned(),
                Value::from(format!("#{color:06x}")),
            );
        }
    }
    for mapping in integers {
        if let Some(value) = mapping
            .keys
            .iter()
            .find_map(|key| filter.named_integer(key))
        {
            let converted = f64::from(value) * mapping.scale + mapping.offset;
            effect
                .params
                .insert(mapping.param.to_owned(), number(converted));
        }
    }
    for (keys, param) in flags {
        if let Some(value) = keys.iter().find_map(|key| filter.named_flag(key)) {
            effect
                .params
                .insert((*param).to_owned(), Value::Bool(value));
        }
    }
}

/// Converts one trackbar using its source values, then applies the destination units.
fn apply_track(
    effect: &mut EffectDocument,
    filter: &ExoFilter,
    mapping: &TrackMapping,
    context: &FilterContext<'_>,
    scalar: bool,
) {
    let Some(track) = mapping
        .keys
        .iter()
        .find_map(|key| filter.named_track(key).or_else(|| track_at(filter, key)))
    else {
        return;
    };
    let motion = context.motion(&track, scalar);
    write_track(
        effect,
        mapping.param,
        &track,
        &motion,
        context.duration,
        |value| value * mapping.scale + mapping.offset,
    );
}

fn write_track(
    effect: &mut EffectDocument,
    param: &str,
    track: &TrackValue,
    motion: &ImportedMotion,
    duration: i32,
    convert: impl Fn(f64) -> f64,
) {
    let (start, interpolation, mut points) = match motion {
        ImportedMotion::Sampled(samples) => (
            convert(samples[0].value),
            "linear",
            samples.iter().skip(1).map(|sample| {
                json!({"frame": sample.frame, "value": number(convert(sample.value)), "interp": "linear"})
            }).collect::<Vec<_>>(),
        ),
        ImportedMotion::Native(interpolation) => {
            let start = convert(track.start);
            let points = track.end.map(&convert)
                .filter(|end| duration > 1 && (start - end).abs() > f64::EPSILON)
                .map(|end| json!({"frame": duration - 1, "value": number(end), "interp": interpolation}))
                .into_iter().collect();
            (start, *interpolation, points)
        }
    };
    effect.params.insert(param.to_owned(), number(start));
    if points.is_empty() && matches!(motion, ImportedMotion::Native(_)) {
        // The original .exo value still rides along with the translated effect.
        return;
    }
    let mut first = json!({"frame": 0, "value": number(start), "interp": interpolation});
    if let Some(name) = &track.motion {
        let mut options = Map::new();
        options.insert("interp".to_owned(), Value::from(interpolation));
        options.insert("exoMotion".to_owned(), Value::from(name.clone()));
        if let Some(parameter) = track.motion_parameter {
            options.insert("exoMotionParameter".to_owned(), Value::from(parameter));
        }
        if matches!(motion, ImportedMotion::Sampled(_)) {
            options.insert("exoMotionEvaluated".to_owned(), Value::Bool(true));
        }
        points.last_mut().unwrap_or(&mut first)["options"] = Value::Object(options);
    }
    effect
        .keyframes
        .get_or_insert_with(Map::new)
        .insert(param.to_owned(), json!({"start": first, "points": points}));
}

/// Reads a positional `trackN` key, which is how script-backed filters store parameters.
fn track_at(filter: &ExoFilter, key: &str) -> Option<TrackValue> {
    let index = key.strip_prefix("track")?;
    let index: usize = index.parse().ok()?;
    filter.track(index)
}

#[derive(Clone, Copy)]
struct MotionName<'a> {
    label: &'a str,
    stem: Option<&'a str>,
}

impl<'a> MotionName<'a> {
    fn parse(text: &'a str) -> Self {
        let Some((index, name)) = text.split_once('@') else {
            // A project file stores a built-in motion as its numeric identifier alone.
            return Self {
                label: match text.trim().parse::<i32>() {
                    Ok(2) => "加減速",
                    Ok(3) => "加速",
                    Ok(4) => "減速",
                    _ => "",
                },
                stem: None,
            };
        };
        let (label, stem) = name
            .rsplit_once('@')
            .map_or((name, None), |(label, stem)| (label, Some(stem.trim())));
        Self {
            label: label.trim(),
            stem: stem.filter(|stem| !stem.is_empty() && index.trim().parse::<i32>().is_ok()),
        }
    }

    fn uf_easing_id(self, parameter: Option<i32>) -> Option<i32> {
        let id = parameter?;
        (self
            .stem
            .is_some_and(|stem| stem.eq_ignore_ascii_case("uf_easing"))
            && matches!(self.label, "easing_普通")
            && (1..=UF_EASING_CURVES.len() as i32).contains(&id))
        .then_some(id)
    }
}

/// Native representation for ordinary uf_easing curves and labelled fallbacks for unknown motions.
fn interpolation_for(motion: MotionName<'_>, parameter: Option<i32>) -> &'static str {
    if let Some(id) = motion.uf_easing_id(parameter) {
        return UF_EASING_CURVES[(id - 1) as usize];
    }
    let name = motion.label.to_ascii_lowercase();
    if name.contains("普通") || name.contains("linear") {
        "linear"
    } else if name.contains("加速") && name.contains("減速") || name.contains("加減速") {
        "ease_in_out_cubic"
    } else if name.contains("加速") {
        "ease_in_cubic"
    } else if name.contains("減速") || name.contains("减速") {
        "ease_out_cubic"
    } else {
        "linear"
    }
}

/// 1-based order of the `ft` table in `easing_aviutl2020.lua`. This order differs
/// from Freya's easing enum order, and the names do not guarantee identical Lua formulas.
const UF_EASING_CURVES: [&str; 41] = [
    "linear",
    "ease_in_quad",
    "ease_out_quad",
    "ease_in_out_quad",
    "ease_out_in_quad",
    "ease_in_cubic",
    "ease_out_cubic",
    "ease_in_out_cubic",
    "ease_out_in_cubic",
    "ease_in_quart",
    "ease_out_quart",
    "ease_in_out_quart",
    "ease_out_in_quart",
    "ease_in_quint",
    "ease_out_quint",
    "ease_in_out_quint",
    "ease_out_in_quint",
    "ease_in_sine",
    "ease_out_sine",
    "ease_in_out_sine",
    "ease_out_in_sine",
    "ease_in_expo",
    "ease_out_expo",
    "ease_in_out_expo",
    "ease_out_in_expo",
    "ease_in_circ",
    "ease_out_circ",
    "ease_in_out_circ",
    "ease_out_in_circ",
    "ease_in_elastic",
    "ease_out_elastic",
    "ease_in_out_elastic",
    "ease_out_in_elastic",
    "ease_in_back",
    "ease_out_back",
    "ease_in_out_back",
    "ease_out_in_back",
    "ease_in_bounce",
    "ease_out_bounce",
    "ease_in_out_bounce",
    "ease_out_in_bounce",
];

/// ExEdit's `align` is an index into its 揃え list; ours is a bit flag.
fn apply_text_alignment(effect: &mut EffectDocument, filter: &ExoFilter) {
    let Some(align) = filter.named_integer("align") else {
        return;
    };
    // ExEdit numbers 文字揃え as an index into its list, not a flag: 0 左寄せ[上], 1 中央揃え[上],
    // 2 右寄せ[上], then the same three for [中] and [下]. The horizontal choice is therefore
    // the remainder modulo three. Reading the value as a bitmask turned 中央揃え[上] (1) into
    // left and 中央揃え[中] (4) into right.
    //
    // 9 and above is 縦書き. This build has no vertical-writing setting, so those keep the
    // default alignment and the original value stays available as `exo_align`.
    if !(0..9).contains(&align) {
        return;
    }
    let alignment = match align % 3 {
        0 => 1, // left
        1 => 4, // centre
        _ => 2, // right
    };
    effect
        .params
        .insert("alignment".to_owned(), Value::from(alignment));
}

/// Fills in parameters the file did not carry from the catalogue's own defaults.
fn apply_metadata_defaults(effect: &mut EffectDocument, metadata: &EffectMetadata) {
    for (key, value) in &metadata.params {
        effect
            .params
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
}

fn number(value: f64) -> Value {
    let value = if value.is_finite() { value } else { 0.0 };
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or_else(|| Value::from(0))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// Finds a media path inside an object's `_exdata` blob.
///
/// ExEdit stores per-object binary data whose layout depends on the object type; for media
/// objects the referenced file name is one of the NUL-terminated strings inside it. Rather
/// than hard-coding an offset that differs per ExEdit build, this scans the blob for
/// NUL-terminated runs that end in a known media extension and keeps the longest one.
pub fn extract_media_path(blob: &[u8], encoding: TextEncoding) -> Option<String> {
    let mut best: Option<&[u8]> = None;
    for segment in blob.split(|byte| *byte == 0) {
        let segment = trim_control(segment);
        if segment.len() < 4 || segment.len() > 1024 {
            continue;
        }
        let Some(extension) = segment.rsplit(|byte| *byte == b'.').next() else {
            continue;
        };
        let extension = String::from_utf8_lossy(extension).to_ascii_lowercase();
        if !MEDIA_EXTENSIONS.contains(&extension.as_str()) {
            continue;
        }
        if best.is_none_or(|current| segment.len() > current.len()) {
            best = Some(segment);
        }
    }
    let segment = best?;
    // The path belongs to the file being imported, so it is written in the document's code
    // page. Detecting it again on a handful of bytes gets it wrong whenever the path holds
    // kanji and no kana — `C:\素材\背景.png` read as GBK — and the clip then points at
    // media that cannot be found.
    Some(encoding.decode(segment))
}

fn trim_control(mut segment: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = segment {
        if first.is_ascii_control() {
            segment = rest;
        } else {
            break;
        }
    }
    segment
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_io::{ProjectDefaults, ProjectSession};

    #[test]
    fn finds_a_media_path_inside_an_exdata_blob() {
        let mut blob = vec![0u8, 0, 0, 0];
        blob.extend_from_slice(b"C:\\media\\clip.mp4");
        blob.push(0);
        blob.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(
            extract_media_path(&blob, TextEncoding::Gbk).as_deref(),
            Some("C:\\media\\clip.mp4")
        );
        assert_eq!(extract_media_path(&[0, 1, 2], TextEncoding::Gbk), None);
        assert_eq!(extract_media_path(b"no-extension", TextEncoding::Gbk), None);
    }

    #[test]
    fn a_media_path_is_read_in_the_document_code_page() {
        // `C:\素材\背景.png` holds kanji and no kana, so detecting the code page on the path
        // alone picked GBK and the clip pointed at media nothing could find. The document's
        // code page is already known by the time the path is read.
        let mut blob = vec![0u8, 0, 0, 0];
        blob.extend_from_slice(b"C:\\");
        blob.extend_from_slice(&[0x91, 0x66, 0x8d, 0xde]); // 素材
        blob.push(b'\\');
        blob.extend_from_slice(&[0x94, 0x77, 0x8c, 0x69]); // 背景
        blob.extend_from_slice(b".png");

        assert_eq!(
            extract_media_path(&blob, TextEncoding::ShiftJis).as_deref(),
            Some(r"C:\素材\背景.png")
        );
    }

    #[test]
    fn prefers_the_longest_media_path() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"a.png");
        blob.push(0);
        blob.extend_from_slice(b"C:\\media\\long-name.mkv");
        blob.push(0);
        assert_eq!(
            extract_media_path(&blob, TextEncoding::Gbk).as_deref(),
            Some("C:\\media\\long-name.mkv")
        );
    }

    #[test]
    fn maps_exedit_motion_labels_onto_our_curves() {
        // The uf_easing script picks its curve by the motion parameter, so the same
        // motion label resolves to a different curve for every parameter: 16 is
        // inOutQuint and 18 is inSine in the script's own 1-based table.
        assert_eq!(
            interpolation_for(MotionName::parse("15@easing_普通@uf_easing"), Some(16)),
            "ease_in_out_quint"
        );
        assert_eq!(
            interpolation_for(MotionName::parse("15@easing_普通@uf_easing"), Some(18)),
            "ease_in_sine"
        );
        assert_eq!(
            interpolation_for(MotionName::parse("15@easing_普通@uf_easing"), Some(1)),
            "linear"
        );
        // A parameter outside the table, or a motion with no script, does not guess.
        assert_eq!(
            interpolation_for(MotionName::parse("15@easing_普通@uf_easing"), Some(42)),
            "linear"
        );
        assert_eq!(
            interpolation_for(MotionName::parse("15@easing_普通@uf_easing"), None),
            "linear"
        );
        assert_eq!(
            interpolation_for(MotionName::parse("2@加減速@builtin"), None),
            "ease_in_out_cubic"
        );
        assert_eq!(
            interpolation_for(MotionName::parse("2"), None),
            "ease_in_out_cubic"
        );
        assert_eq!(
            interpolation_for(MotionName::parse("3"), None),
            "ease_in_cubic"
        );
        assert_eq!(
            interpolation_for(MotionName::parse("3@加速@builtin"), None),
            "ease_in_cubic"
        );
        assert_eq!(
            interpolation_for(MotionName::parse("4@減速@builtin"), None),
            "ease_out_cubic"
        );
        assert_eq!(
            interpolation_for(MotionName::parse("7@不明@builtin"), None),
            "linear"
        );
        for mode in ["easing_插值", "easing_物件"] {
            assert_eq!(
                interpolation_for(MotionName::parse(&format!("15@{mode}@uf_easing")), Some(16)),
                "linear"
            );
        }
    }

    /// A text object with a mapped effect and a script object, as the Chinese pack writes them.
    fn sample() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=100\r\nlength=120\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n",
        );
        bytes.extend_from_slice(b"[0]\r\nstart=11\r\nend=40\r\nlayer=3\r\noverlay=1\r\n");
        bytes.extend_from_slice(b"[0.0]\r\n_name=");
        bytes.extend_from_slice(&[0xce, 0xc4, 0xb1, 0xbe]); // 文本
        bytes.extend_from_slice(b"\r\n\xb4\xf3\xd0\xa1=36\r\n"); // 大小
        // type 3 is 縁取り文字, the style that draws color2 as an outline.
        bytes.extend_from_slice(b"color=ff8000\r\ncolor2=000000\r\nalign=1\r\nB=1\r\ntype=3\r\n");
        bytes.extend_from_slice(b"font=");
        bytes.extend_from_slice(&[0xba, 0xda, 0xcc, 0xe5]); // 黑体
        bytes.extend_from_slice(b"\r\ntext=604f7d59\r\n"); // 你好 in UTF-16LE
        bytes.extend_from_slice(b"[0.1]\r\n_name=");
        bytes.extend_from_slice(&[0xc4, 0xa3, 0xba, 0xfd]); // 模糊
        bytes.extend_from_slice(b"\r\n\xb7\xb6\xce\xa7=8\r\n"); // 范围
        bytes.extend_from_slice(b"[0.2]\r\n_name=");
        bytes.extend_from_slice(&[0xb1, 0xea, 0xd7, 0xbc, 0xca, 0xf4, 0xd0, 0xd4]); // 标准属性
        bytes.extend_from_slice(
            b"\r\nX=100.0,300.0,15@easing_\xc6\xd5\xcd\xa8@uf_easing,16\r\nY=-50.0\r\nZ=0.0\r\n\
              \xcb\xf5\xb7\xc5\xc2\xca=150.00\r\n\xcd\xb8\xc3\xf7\xb6\xc8=20.0\r\n\
              \xd0\xfd\xd7\xaa=0.00\r\nblend=2\r\n",
        );
        bytes.extend_from_slice(b"[1]\r\nstart=1\r\nend=30\r\nlayer=1\r\n[1.0]\r\n_name=");
        bytes.extend_from_slice(&[0xd7, 0xd4, 0xb6, 0xa8, 0xd2, 0xe5, 0xce, 0xef, 0xbc, 0xfe]);
        bytes.extend_from_slice(
            b"\r\nname=uf_easing\r\nparam=local P_VIEW=1;\r\ntrack0=0.00\r\ncheck0=1\r\n",
        );
        bytes
    }

    fn scene() -> SceneDocument {
        let session = ProjectSession::blank_with(ProjectDefaults::default());
        session.document.scenes[0].clone()
    }

    /// A project holding the scene the tests import into and no clips, so nothing can collide
    /// with an import unless a test puts it there.
    fn empty_project() -> ProjectDocument {
        ProjectSession::blank_with(ProjectDefaults::default()).document
    }

    #[test]
    fn translates_text_transform_and_mapped_effects() {
        let (catalog, _) = EffectCatalog::load();
        let file = ExoFile::parse(&sample()).expect("sample object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            10,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.clips.len(), 2);
        assert_eq!(outcome.report.objects, 2);

        let text = &outcome.clips[0];
        assert_eq!(text.id, 10);
        assert_eq!(text.clip_type, "text");
        assert_eq!((text.start, text.duration, text.layer), (10, 30, 2));
        // The sample writes overlay=1 without clipping=1, which is what ExEdit emits
        // for an ordinary media or media-filter object.
        assert!(!text.clip_by_upper_object);
        assert_eq!(text.effects[0].id, "transform");
        assert_eq!(text.effects[1].id, "blur");
        assert_eq!(text.effects[1].params["size"], Value::from(8.0));
        assert_eq!(text.effects[2].id, "text");

        let body = &text.effects[2].params;
        assert_eq!(body["text"], Value::from("你好"));
        assert_eq!(body["fontFamily"], Value::from("黑体"));
        assert_eq!(body["fontSize"], Value::from(36.0));
        assert_eq!(body["color"], Value::from("#ff8000"));
        assert_eq!(body["outlineColor"], Value::from("#000000"));
        assert_eq!(body["outlineEnabled"], Value::Bool(true));
        assert_eq!(body["fontBold"], Value::Bool(true));
        // ExEdit numbers 文字揃え from zero, so 1 is 中央揃え[上]: the centre.
        assert_eq!(body["alignment"], Value::from(4));

        let transform = &text.effects[0].params;
        assert_eq!(transform["y"], Value::from(-50.0));
        assert_eq!(transform["scale"], Value::from(150.0));
        // ExEdit's 透明度=20.0 means a fifth of the way towards invisible.
        assert_eq!(transform["opacity"], Value::from(0.8));
        assert_eq!(transform["blendMode"], Value::from("乗算"));

        // The trackbar range becomes a keyframe track whose end value is 300.
        let track = &text.effects[0].keyframes.as_ref().expect("keyframes")["x"];
        assert_eq!(track["start"]["value"], Value::from(100.0));
        assert_eq!(track["points"][0]["value"], Value::from(300.0));
        // The object runs frames 11..=40, so the clip is 30 frames long and the end point
        // belongs on frame 29. Written at 0 it was dropped by track normalization, which
        // keeps only points with 0 < frame <= duration, and the value stayed at the start.
        assert_eq!(track["points"][0]["frame"], Value::from(29));
        assert_eq!(
            track["points"][0]["options"]["exoMotionParameter"],
            Value::from(16)
        );
        // The motion named the uf_easing script with parameter 16, which is inOutQuint in
        // its table: the import lands on the exact curve, not a linear stand-in.
        assert_eq!(
            track["points"][0]["interp"],
            Value::from("ease_in_out_quint")
        );
    }

    #[test]
    fn base_ripple_maps_pixel_units_and_advanced_mode_stays_a_placeholder() {
        let (catalog, _) = EffectCatalog::load();
        for (tail, placeholders) in [
            ("_exdata=000000000000000000000000\r\n", 0),
            ("_exdata=010000000000000000000000\r\n", 1),
            ("num=2\r\ninterval=1\r\nadd=0\r\n", 1),
        ] {
            let data = format!(
                "[exedit]\r\nwidth=640\r\nheight=360\r\nrate=30\r\nscale=1\r\nlength=30\r\n\
                 [0]\r\nstart=1\r\nend=30\r\nlayer=1\r\n\
                 [0.0]\r\n_name=テキスト\r\ntext=4F4D4F4D\r\nsize=2\r\n\
                 [0.1]\r\n_name=波紋\r\n中心X=12.0\r\n中心Y=-3.0\r\n幅=82.7\r\n高さ=86.4,0.0,1\r\n速度=281.6\r\n{tail}\
                 [0.2]\r\n_name=標準描画\r\nX=0.0\r\nY=0.0\r\n"
            );
            let file = ExoFile::parse(data.as_bytes()).expect("ripple object");
            let outcome = plan_import(
                &file,
                &scene(),
                &empty_project(),
                &catalog,
                1,
                ImportPlacement::default(),
            );
            assert_eq!(outcome.report.placeholders, placeholders, "{tail}");
            let effect = outcome.clips[0]
                .effects
                .iter()
                .find(|effect| effect.id == "exo_ripple");
            if placeholders == 0 {
                let effect = effect.expect("base ripple maps");
                assert_eq!(effect.params["centerX"], Value::from(12.0));
                assert_eq!(effect.params["centerY"], Value::from(-3.0));
                assert_eq!(effect.params["wavelength"], Value::from(82.7));
                assert_eq!(effect.params["amplitude"], Value::from(86.4));
                assert_eq!(effect.params["speed"], Value::from(281.6));
            } else {
                assert!(effect.is_none());
            }
        }
    }

    #[test]
    fn japanese_shadow_name_and_its_strength_track_are_recognized() {
        let (catalog, _) = EffectCatalog::load();
        let data = "[exedit]\r\nwidth=640\r\nheight=360\r\nrate=30\r\nscale=1\r\nlength=30\r\n\
                    [0]\r\nstart=1\r\nend=30\r\nlayer=1\r\n\
                    [0.0]\r\n_name=テキスト\r\ntext=4F4D4F4D\r\nsize=2\r\n\
                    [0.1]\r\n_name=シャドー\r\nX=12.0\r\nY=-8.0\r\n濃さ=40.0\r\n拡散=5.0\r\n\
                    [0.2]\r\n_name=標準描画\r\nX=0.0\r\nY=0.0\r\n";
        let file = ExoFile::parse(data.as_bytes()).expect("shadow object");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );
        let effect = outcome.clips[0]
            .effects
            .iter()
            .find(|effect| effect.id == "drop_shadow")
            .expect("Japanese shadow alias resolves");
        assert_eq!(effect.params["x"], Value::from(12.0));
        assert_eq!(effect.params["y"], Value::from(-8.0));
        assert_eq!(effect.params["radius"], Value::from(5.0));
        assert_eq!(effect.params["opacity"], Value::from(40.0));
    }

    #[test]
    fn exedit_invert_maps_its_five_flags_to_the_existing_inverter() {
        let (catalog, _) = EffectCatalog::load();
        for (name, flags) in [
            (
                "反転",
                "左右反転=1\r\n上下反転=1\r\n輝度反転=1\r\n色相反転=0\r\n透明度反転=1\r\n",
            ),
            (
                "翻转",
                "左右翻转=1\r\n上下翻转=1\r\n亮度反转=1\r\n色相反转=0\r\n透明度反转=1\r\n",
            ),
        ] {
            let data = format!(
                "[exedit]\r\nwidth=640\r\nheight=360\r\nrate=30\r\nscale=1\r\nlength=30\r\n\
                 [0]\r\nstart=1\r\nend=30\r\nlayer=1\r\n\
                 [0.0]\r\n_name=テキスト\r\ntext=4F4D4F4D\r\nsize=2\r\n\
                 [0.1]\r\n_name={name}\r\n{flags}\
                 [0.2]\r\n_name=標準描画\r\nX=0.0\r\nY=0.0\r\n"
            );
            let file = ExoFile::parse(data.as_bytes()).expect("invert object");
            let outcome = plan_import(
                &file,
                &scene(),
                &empty_project(),
                &catalog,
                1,
                ImportPlacement::default(),
            );
            let effect = outcome.clips[0]
                .effects
                .iter()
                .find(|effect| effect.id == "aviutl_invert")
                .expect("invert filter");
            for (param, expected) in [
                ("flipX", true),
                ("flipY", true),
                ("luma", true),
                ("chroma", false),
                ("alpha", true),
            ] {
                assert_eq!(
                    effect.params[param],
                    Value::Bool(expected),
                    "{name}: {param}"
                );
            }
        }
    }

    #[test]
    fn exedit_color_shift_imports_its_own_type_and_tracks() {
        let (catalog, _) = EffectCatalog::load();
        for (type_entry, expected_type) in [("type=2", 2.0), ("_exdata=01000000", 1.0)] {
            let data = format!(
                "[exedit]\r\nwidth=640\r\nheight=360\r\nrate=30\r\nscale=1\r\nlength=30\r\n\
                 [0]\r\nstart=1\r\nend=30\r\nlayer=1\r\n\
                 [0.0]\r\n_name=テキスト\r\ntext=4F4D4F4D\r\nsize=2\r\n\
                 [0.1]\r\n_name=色ずれ\r\nずれ幅=5.0,10.0,1\r\n角度=30.0\r\n強さ=100.0\r\n{type_entry}\r\n\
                 [0.2]\r\n_name=標準描画\r\nX=0.0\r\nY=0.0\r\n"
            );
            let file = ExoFile::parse(data.as_bytes()).expect("color shift object");
            let outcome = plan_import(
                &file,
                &scene(),
                &empty_project(),
                &catalog,
                1,
                ImportPlacement::default(),
            );
            let effect = outcome.clips[0]
                .effects
                .iter()
                .find(|effect| effect.id == "exo_color_shift")
                .expect("color shift effect");
            assert_eq!(effect.params["shiftType"], Value::from(expected_type));
            assert_eq!(effect.params["angle"], Value::from(30.0));
            assert_eq!(effect.params["width"], Value::from(5.0));
        }
    }

    #[test]
    fn classic_group_control_imports_with_its_layer_range() {
        let (catalog, _) = EffectCatalog::load();
        for range in ["range=1", "_exdata=01000000"] {
            let data = format!(
                "[exedit]\r\nwidth=640\r\nheight=360\r\nrate=30\r\nscale=1\r\nlength=30\r\n\
                 [0]\r\nstart=1\r\nend=30\r\nlayer=2\r\n\
                 [0.0]\r\n_name=グループ制御\r\nX=10.0\r\nY=20.0\r\nZ=0.0\r\n\
                 拡大率=150.0\r\nX軸回転=0.0\r\nY軸回転=0.0\r\nZ軸回転=0.0\r\n\
                 上位グループ制御の影響を受ける=0\r\n同じグループのオブジェクトを対象にする=0\r\n{range}\r\n"
            );
            let file = ExoFile::parse(data.as_bytes()).expect("group control object file");
            let outcome = plan_import(
                &file,
                &scene(),
                &empty_project(),
                &catalog,
                1,
                ImportPlacement::default(),
            );
            assert_eq!(outcome.clips.len(), 1, "{range}");
            let clip = &outcome.clips[0];
            assert_eq!(clip.clip_type, "GroupControl", "{range}");
            assert_eq!(clip.effects.len(), 1, "{range}");
            let effect = &clip.effects[0];
            assert_eq!(effect.id, "GroupControl", "{range}");
            assert_eq!(effect.params["layerCount"], Value::from(1), "{range}");
            assert_eq!(effect.params["x"], Value::from(10.0), "{range}");
            assert_eq!(effect.params["y"], Value::from(20.0), "{range}");
            assert_eq!(effect.params["scale"], Value::from(150.0), "{range}");
            assert_eq!(
                effect.params["inheritsUpper"],
                Value::Bool(false),
                "{range}"
            );
            assert_eq!(
                effect.params["sameGroupOnly"],
                Value::Bool(false),
                "{range}"
            );
        }
    }

    #[test]
    fn nonuniform_zoom_keeps_its_axis_tracks() {
        let (catalog, _) = EffectCatalog::load();
        let data = "[exedit]\r\nwidth=640\r\nheight=360\r\nrate=30\r\nscale=1\r\nlength=30\r\n\
                    [0]\r\nstart=1\r\nend=30\r\nlayer=2\r\n\
                    [0.0]\r\n_name=拡大率\r\n拡大率=100.0\r\nX=120.0,100.0,1\r\nY=100.0\r\n";
        let file = ExoFile::parse(data.as_bytes()).expect("zoom object");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );
        let clip = &outcome.clips[0];
        assert_eq!(clip.clip_type, "frame_buffer");
        let ids: Vec<&str> = clip.effects.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["frame_buffer", "exo_zoom"]);
        assert_eq!(clip.effects[0].params["replaceBelow"], Value::Bool(true));
        assert_eq!(clip.effects[1].params["x"], Value::from(120.0));
        assert_eq!(clip.effects[1].params["y"], Value::from(100.0));
    }

    #[test]
    fn standalone_position_becomes_a_frame_buffer_transform() {
        let (catalog, _) = EffectCatalog::load();
        let data = "[exedit]\r\nwidth=640\r\nheight=360\r\nrate=30\r\nscale=1\r\nlength=30\r\n\
                    [0]\r\nstart=1\r\nend=30\r\nlayer=3\r\n[0.0]\r\n_name=座標\r\nX=58.0\r\nY=-58.0\r\nZ=0.0\r\n";
        let file = ExoFile::parse(data.as_bytes()).expect("basic effect object");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );
        let clip = &outcome.clips[0];
        assert_eq!(clip.clip_type, "frame_buffer");
        let ids: Vec<&str> = clip.effects.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["frame_buffer", "transform"]);
        assert_eq!(clip.effects[0].params["replaceBelow"], Value::Bool(true));
        assert_eq!(clip.effects[1].params["x"], Value::from(58.0));
        assert_eq!(clip.effects[1].params["y"], Value::from(-58.0));
    }

    #[test]
    fn a_filter_object_imports_as_a_frame_buffer_with_its_filter() {
        let (catalog, _) = EffectCatalog::load();
        let data = "[exedit]\r\nwidth=640\r\nheight=360\r\nrate=30\r\nscale=1\r\nlength=30\r\n\
                    [0]\r\nstart=1\r\nend=30\r\nlayer=2\r\noverlay=1\r\n\
                    [0.0]\r\n_name=放射ブラー\r\n範囲=50.0,0.0,1\r\nX=0\r\nY=0\r\nサイズ固定=0\r\n";
        let file = ExoFile::parse(data.as_bytes()).expect("object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.clips.len(), 1);
        let clip = &outcome.clips[0];
        assert_eq!(clip.clip_type, "frame_buffer");
        assert_eq!(clip.effects[0].id, "frame_buffer");
        assert_eq!(clip.effects[0].params["replaceBelow"], Value::Bool(true));
        assert_eq!(clip.effects[1].id, "radial_blur");
        assert!(clip.effects[1].enabled);
    }

    #[test]
    fn only_the_clipping_flag_clips_a_clip_by_the_object_above() {
        let (catalog, _) = EffectCatalog::load();
        // ExEdit writes overlay=1 for every media/media-filter object and a
        // separate clipping=1 when 上のオブジェクトでクリッピング is enabled.
        let data = "[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=1\r\nlength=30\r\n\
                    [0]\r\nstart=1\r\nend=30\r\nlayer=1\r\noverlay=1\r\n[0.0]\r\n_name=文本\r\n\
                    [1]\r\nstart=1\r\nend=30\r\nlayer=2\r\noverlay=1\r\nclipping=1\r\n\
                    [1.0]\r\n_name=文本\r\n";
        let file = ExoFile::parse(data.as_bytes()).expect("object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.clips.len(), 2);
        assert!(!outcome.clips[0].clip_by_upper_object);
        assert!(outcome.clips[1].clip_by_upper_object);
    }

    #[test]
    fn a_negative_text_spacing_written_as_a_byte_becomes_signed() {
        let (catalog, _) = EffectCatalog::load();
        // AviUtl writes the two spacing bytes as unsigned digits; -4 arrives as 252 and
        // -100 as 156.
        let data = "[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=1\r\n\
                    [0]\r\nstart=1\r\nend=30\r\nlayer=1\r\n[0.0]\r\n_name=テキスト\r\n\
                    spacing_x=252\r\nspacing_y=156\r\n";
        let file = ExoFile::parse(data.as_bytes()).expect("text object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );
        let text = outcome
            .clips
            .iter()
            .flat_map(|clip| &clip.effects)
            .find(|effect| effect.id == "text")
            .expect("a text effect");
        assert_eq!(text.params["letterSpacing"], Value::from(-4.0));
        assert_eq!(text.params["lineSpacing"], Value::from(-100.0));
    }

    #[test]
    fn translates_the_figure_object_into_a_regular_polygon() {
        let (catalog, _) = EffectCatalog::load();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=100\r\nlength=120\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n[0]\r\nstart=1\r\nend=30\r\nlayer=1\r\n[0.0]\r\n_name=",
        );
        bytes.extend_from_slice(&[0xcd, 0xbc, 0xd0, 0xce]); // 图形
        bytes.extend_from_slice(b"\r\n\xb4\xf3\xd0\xa1=30\r\n"); // 大小 = 30
        bytes.extend_from_slice(b"\xb3\xa4\xbf\xed\xb1\xc8=50.0\r\n"); // 长宽比 = 50
        bytes.extend_from_slice(b"\xcf\xdf\xbf\xed=4000\r\n"); // 线宽 = 4000
        bytes.extend_from_slice(b"type=4\r\ncolor=ffffff\r\nname=\r\n");
        let file = ExoFile::parse(&bytes).expect("figure object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.clips.len(), 1);
        let clip = &outcome.clips[0];
        // Type 4 is the pentagon, and a figure is two half-extents across.
        assert_eq!(clip.clip_type, "polygon_shape");
        let body = &clip.effects[0].params;
        assert_eq!(body["sides"], Value::from(5));
        assert_eq!(body["sizeW"], Value::from(60.0));
        assert_eq!(body["sizeH"], Value::from(30.0));
        assert_eq!(body["strokeWidth"], Value::from(40.0));
        assert_eq!(body["color"], Value::from("#ffffff"));
        assert_eq!(outcome.report.placeholders, 0);
    }

    #[test]
    fn an_animated_figure_size_ends_on_the_clips_last_frame() {
        // 大小 from 20 to 40 over an object that runs frames 1..=30: a 30-frame clip whose end
        // keyframe belongs on frame 29. Written at 0, normalization dropped it.
        let (catalog, _) = EffectCatalog::load();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=100\r\nlength=120\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n[0]\r\nstart=1\r\nend=30\r\nlayer=1\r\n[0.0]\r\n_name=",
        );
        bytes.extend_from_slice(&[0xcd, 0xbc, 0xd0, 0xce]); // 图形
        bytes.extend_from_slice(b"\r\n");
        bytes.extend_from_slice(&[0xb4, 0xf3, 0xd0, 0xa1]); // 大小
        bytes.extend_from_slice(b"=20,40,0\r\ntype=2\r\ncolor=ffffff\r\n");
        let file = ExoFile::parse(&bytes).expect("figure object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );
        let clip = &outcome.clips[0];
        let track = &clip.effects[0]
            .keyframes
            .as_ref()
            .expect("the animated size keeps keyframes")["sizeW"];
        assert_eq!(track["start"]["value"], Value::from(40.0));
        assert_eq!(track["points"][0]["value"], Value::from(80.0));
        assert_eq!(track["points"][0]["frame"], Value::from(29));
    }

    #[test]
    fn a_stock_japanese_figure_keeps_its_shape_and_size() {
        // A Japanese install names the tracks サイズ, 縦横比 and ライン幅, and numbers the
        // figure types from zero: type 1 is 円. Reading only the CN spellings left every
        // stock figure at size 30 with no stroke, and a one-based table drew 円 as the
        // rectangle and 四角形 as a 64-gon.
        let (catalog, _) = EffectCatalog::load();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=100\r\nlength=120\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n[0]\r\nstart=1\r\nend=30\r\nlayer=1\r\n[0.0]\r\n_name=",
        );
        bytes.extend_from_slice(&[0x90, 0x7d, 0x8c, 0x60]); // 図形
        bytes.extend_from_slice(b"\r\n");
        bytes.extend_from_slice(&[0x83, 0x54, 0x83, 0x43, 0x83, 0x59]); // サイズ
        bytes.extend_from_slice(b"=40\r\n");
        bytes.extend_from_slice(&[0x8f, 0x63, 0x89, 0xa1, 0x94, 0xe4]); // 縦横比
        bytes.extend_from_slice(b"=50.0\r\n");
        bytes.extend_from_slice(&[0x83, 0x89, 0x83, 0x43, 0x83, 0x93, 0x95, 0x9d]); // ライン幅
        bytes.extend_from_slice(b"=200\r\n");
        bytes.extend_from_slice(b"type=1\r\ncolor=00ff00\r\n");

        let file = ExoFile::parse(&bytes).expect("figure object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );
        let body = &outcome.clips[0].effects[0].params;
        assert_eq!(outcome.clips[0].clip_type, "polygon_shape");
        assert_eq!(body["sides"], Value::from(64), "type 1 is 円");
        assert_eq!(
            body["sizeW"],
            Value::from(80.0),
            "サイズ reached the importer"
        );
        assert_eq!(body["sizeH"], Value::from(40.0), "縦横比 shrank one axis");
        assert_eq!(
            body["strokeWidth"],
            Value::from(2.0),
            "ライン幅 reached the importer"
        );
        assert_eq!(body["color"], Value::from("#00ff00"));
        assert_eq!(outcome.report.placeholders, 0);
    }

    #[test]
    fn every_built_in_figure_type_points_at_a_catalogue_object() {
        let (catalog, _) = EffectCatalog::load();
        for kind in 0..=6 {
            let mapping = crate::exo_mapping::figure_mapping(kind);
            assert!(
                catalog.find(mapping.object_id).is_some(),
                "figure type {kind} maps to {}, which is not in the catalogue",
                mapping.object_id
            );
            assert!(mapping.sides >= 3, "figure type {kind} is not a polygon");
        }
        // The stored value is zero-based, in the order the 図形 dialog lists the types.
        assert_eq!(crate::exo_mapping::figure_mapping(0).object_id, "rect");
        assert_eq!(
            crate::exo_mapping::figure_mapping(1).sides,
            64,
            "円 is the dense polygon"
        );
        assert_eq!(
            crate::exo_mapping::figure_mapping(2).object_id,
            "rect",
            "四角形 is the rectangle"
        );
        assert_eq!(crate::exo_mapping::figure_mapping(3).sides, 3);
        assert_eq!(crate::exo_mapping::figure_mapping(4).sides, 5);
        assert_eq!(crate::exo_mapping::figure_mapping(5).sides, 6);
        assert_eq!(
            crate::exo_mapping::figure_mapping(6).shape_type,
            Some("star")
        );
        // A value the file should never hold still has to resolve to something drawable
        // rather than panicking on the import path.
        assert_eq!(
            crate::exo_mapping::figure_mapping(99).object_id,
            crate::exo_mapping::figure_mapping(0).object_id
        );
    }

    #[test]
    fn report_details_list_notes_and_cap_the_rest() {
        let report = ImportReport {
            objects: 3,
            translated: 2,
            scripts: 0,
            disabled_scripts: 0,
            placeholders: 1,
            script_descriptions_omitted: 0,
            notes: vec![
                "动画效果: preserved".to_owned(),
                "自定义物件: preserved".to_owned(),
                "图形: preserved".to_owned(),
            ],
        };
        let details = report.details(2);
        assert!(details.starts_with(&report.summary()));
        assert!(details.contains("动画效果"));
        assert!(details.contains("自定义物件"));
        assert!(!details.contains("图形: preserved"));
        assert!(details.contains("… and 1 more"));

        let clean = ImportReport {
            objects: 1,
            translated: 1,
            ..ImportReport::default()
        };
        assert_eq!(clean.details(5), clean.summary());
    }

    #[test]
    fn a_plain_text_keeps_no_outline_and_its_alignment() {
        // Every text object carries `color2`; only the 縁取り文字 styles draw it. ExEdit also
        // numbers 文字揃え from zero, so 0/1/2 are left/centre/right on the first row and 3/4/5
        // the same three centred vertically.
        let (catalog, _) = EffectCatalog::load();
        let text_body = |decoration: i32, align: i32| {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(
                b"[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=100\r\n\
                  length=60\r\naudio_rate=48000\r\naudio_ch=2\r\n[0]\r\nstart=1\r\n\
                  end=10\r\nlayer=1\r\n[0.0]\r\n_name=",
            );
            bytes.extend_from_slice(&[0xce, 0xc4, 0xb1, 0xbe]); // 文本
            bytes.extend_from_slice(
                format!(
                    "\r\ntext=4100\r\ncolor=ffffff\r\ncolor2=000000\r\ntype={decoration}\r\n\
                     align={align}\r\n"
                )
                .as_bytes(),
            );
            let file = ExoFile::parse(&bytes).expect("text object file");
            plan_import(
                &file,
                &scene(),
                &empty_project(),
                &catalog,
                1,
                ImportPlacement::default(),
            )
            .clips[0]
                .effects[0]
                .params
                .clone()
        };

        assert_eq!(text_body(0, 0)["outlineEnabled"], Value::Bool(false));
        assert_eq!(text_body(0, 0)["alignment"], Value::from(1), "0 is left");
        assert_eq!(text_body(3, 1)["outlineEnabled"], Value::Bool(true));
        assert_eq!(text_body(4, 1)["alignment"], Value::from(4), "1 is centre");
        assert_eq!(text_body(0, 2)["alignment"], Value::from(2), "2 is right");
        assert_eq!(text_body(0, 4)["alignment"], Value::from(4), "4 is centre");
        assert_eq!(
            text_body(0, 12)["alignment"],
            Value::from(4),
            "12 is 縦書き, which keeps the default"
        );
    }

    #[test]
    fn transparency_arrives_as_opacity() {
        // ExEdit writes 透明度 with 0 opaque and 100 invisible; our transform takes `opacity`
        // with 1 opaque. Read straight across, a stock object (透明度=0.0) came in fully
        // transparent, so an imported project previewed black and anything the author had
        // faded out arrived solid.
        let (catalog, _) = EffectCatalog::load();
        let opacity_for = |transparency: &str| {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(
                b"[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=100\r\n\
                  length=60\r\naudio_rate=48000\r\naudio_ch=2\r\n[0]\r\nstart=1\r\n\
                  end=10\r\nlayer=1\r\n[0.0]\r\n_name=",
            );
            bytes.extend_from_slice(&[0xce, 0xc4, 0xb1, 0xbe]); // 文本
            bytes.extend_from_slice(b"\r\ntext=4100\r\n[0.1]\r\n_name=");
            bytes.extend_from_slice(&[0xb1, 0xea, 0xd7, 0xbc, 0xca, 0xf4, 0xd0, 0xd4]); // 标准属性
            bytes.extend_from_slice(b"\r\n");
            bytes.extend_from_slice(&[0xcd, 0xb8, 0xc3, 0xf7, 0xb6, 0xc8]); // 透明度
            bytes.extend_from_slice(format!("={transparency}\r\n").as_bytes());
            let file = ExoFile::parse(&bytes).expect("object file");
            let outcome = plan_import(
                &file,
                &scene(),
                &empty_project(),
                &catalog,
                1,
                ImportPlacement::default(),
            );
            outcome.clips[0].effects[0].params["opacity"].clone()
        };
        assert_eq!(opacity_for("0.0"), Value::from(1.0), "opaque stays visible");
        assert_eq!(
            opacity_for("100.0"),
            Value::from(0.0),
            "invisible stays hidden"
        );
        assert_eq!(opacity_for("20.0"), Value::from(0.8));
    }

    #[test]
    fn both_spellings_of_the_drawing_filter_resolve_to_the_transform() {
        let (catalog, _) = EffectCatalog::load();
        // 標準描画 is what stock ExEdit writes; the CN pack writes 标准属性. A file from
        // either pack has to produce the same effect.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=100\r\nlength=60\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n[0]\r\nstart=1\r\nend=10\r\nlayer=1\r\n[0.0]\r\n_name=",
        );
        bytes.extend_from_slice(&[0xce, 0xc4, 0xb1, 0xbe]); // 文本
        bytes.extend_from_slice(b"\r\ntext=4100\r\n[0.1]\r\n_name=");
        // 標準描画 in GBK
        bytes.extend_from_slice(&[0x98, 0xcb, 0x9c, 0xca, 0xc3, 0xe8, 0xbb, 0xad]);
        bytes.extend_from_slice(b"\r\nX=10.0\r\nY=20.0\r\n");
        let file = ExoFile::parse(&bytes).expect("file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );

        assert_eq!(outcome.clips[0].effects[0].id, "transform");
        assert_eq!(
            outcome.clips[0].effects[0].params["x"],
            Value::from(10.0),
            "the drawn position comes through the transform"
        );
    }

    #[test]
    fn a_preserved_script_names_the_file_it_needs() {
        let (catalog, _) = EffectCatalog::load();
        let file = ExoFile::parse(&sample()).expect("sample object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            10,
            ImportPlacement::default(),
        );
        let note = outcome
            .report
            .notes
            .iter()
            .find(|note| note.contains("自定义物件"))
            .expect("the script object is noted");
        assert!(
            note.contains("uf_easing"),
            "the note has to name the script: {note}"
        );
        // A filter with no script identifier keeps the plain wording.
        let plain = placeholder_note("图形", None);
        assert!(plain.contains("no Freya NLE equivalent"));
        assert!(!plain.contains("needs the ExEdit script"));
        // Built-in ExEdit capabilities get their own wording so a reader can tell
        // "not ported yet" from "Freya has no counterpart at all".
        assert!(placeholder_note("グループ制御", None).contains("built-in ExEdit object"));
        assert!(placeholder_note("波紋", None).contains("built-in ExEdit effect"));
    }

    #[test]
    fn an_unchanged_media_path_keeps_the_original_exdata() {
        let (catalog, _) = EffectCatalog::load();
        // A media object whose blob carries a flag before the path, as ExEdit lays it out.
        let blob: [u8; 12] = [1, 0, 0, 0, b'C', b':', b'\\', b'a', b'.', b'p', b'n', b'g'];
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=100\r\nlength=60\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n[0]\r\nstart=1\r\nend=10\r\nlayer=1\r\n[0.0]\r\n_name=",
        );
        bytes.extend_from_slice(&[0xcd, 0xbc, 0xc6, 0xac, 0xce, 0xc4, 0xbc, 0xfe]); // 图片文件
        bytes.extend_from_slice(b"\r\n_exdata=");
        for byte in blob {
            bytes.extend_from_slice(format!("{byte:02x}").as_bytes());
        }
        bytes.extend_from_slice(b"\r\n[0.1]\r\n_name=");
        bytes.extend_from_slice(&[0xb1, 0xea, 0xd7, 0xbc, 0xca, 0xf4, 0xd0, 0xd4]); // 标准属性
        bytes.extend_from_slice(b"\r\nX=0.0\r\n");

        let file = ExoFile::parse(&bytes).expect("media object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.clips.len(), 1);
        let image = outcome.clips[0]
            .effects
            .iter()
            .find(|effect| effect.id == "image")
            .expect("the image object translated");
        assert_eq!(image.params["path"], Value::from("C:\\a.png"));
        // The blob itself is kept on the effect: it is the only record of what the file
        // carried, and the path extracted from it is what the clip actually uses.
        let kept = image.params["exoExdata"]
            .as_str()
            .expect("the source blob is preserved");
        assert_eq!(
            kept,
            blob.iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            "the original blob is kept byte for byte"
        );
    }

    #[test]
    fn a_shift_jis_file_is_read_in_its_own_code_page() {
        let (catalog, _) = EffectCatalog::load();
        // A stock Japanese install: Shift-JIS テキスト and 標準描画.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=100\r\nlength=60\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n[0]\r\nstart=1\r\nend=10\r\nlayer=1\r\n[0.0]\r\n_name=",
        );
        bytes.extend_from_slice(&[0x83, 0x65, 0x83, 0x4c, 0x83, 0x58, 0x83, 0x67]); // テキスト
        bytes.extend_from_slice(b"\r\ntext=4100\r\n[0.1]\r\n_name=");
        bytes.extend_from_slice(&[0x95, 0x57, 0x8f, 0x80, 0x95, 0x60, 0x89, 0xe6]); // 標準描画
        bytes.extend_from_slice(b"\r\nX=10.0\r\n");
        let file = ExoFile::parse(&bytes).expect("shift-jis object file");
        assert_eq!(file.encoding, freya_nle_core::exo::TextEncoding::ShiftJis);

        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.clips.len(), 1);
        // Both Japanese names resolved, which is the point: the reader decoded the file with
        // the code page it was written in, so neither fell back to a placeholder.
        assert_eq!(outcome.clips[0].effects[0].id, "transform");
        assert_eq!(outcome.clips[0].effects[1].id, "text");

        let body = outcome.clips[0]
            .effects
            .iter()
            .find(|effect| effect.id == "text")
            .expect("the text object translated");
        assert_eq!(body.params["text"], Value::from("A"));
    }

    #[test]
    fn stock_japanese_media_object_names_translate() {
        let (catalog, _) = EffectCatalog::load();
        // Stock ExEdit names the media objects 動画ファイル, 画像ファイル, and 音声ファイル.
        // Reading them as unknown turned every media object of a real project into a
        // disabled placeholder, so the file link never reached the clip.
        let blob: [u8; 9] = [b'C', b':', b'\\', b'a', b'.', b'p', b'n', b'g', 0];
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=100\r\nlength=60\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n",
        );
        for (index, name) in [
            &[
                0x93u8, 0xae, 0x89, 0xe6, 0x83, 0x74, 0x83, 0x40, 0x83, 0x43, 0x83, 0x8b,
            ][..],
            &[
                0x89, 0xe6, 0x91, 0x9c, 0x83, 0x74, 0x83, 0x40, 0x83, 0x43, 0x83, 0x8b,
            ],
            &[
                0x89, 0xb9, 0x90, 0xba, 0x83, 0x74, 0x83, 0x40, 0x83, 0x43, 0x83, 0x8b,
            ],
        ]
        .into_iter()
        .enumerate()
        {
            bytes.extend_from_slice(
                format!(
                    "[{index}]\r\nstart=1\r\nend=10\r\nlayer={}\r\n[{index}.0]\r\n_name=",
                    index + 1
                )
                .as_bytes(),
            );
            bytes.extend_from_slice(name);
            bytes.extend_from_slice(b"\r\n_exdata=");
            for byte in blob {
                bytes.extend_from_slice(format!("{byte:02x}").as_bytes());
            }
            bytes.extend_from_slice(b"\r\n");
        }

        let file = ExoFile::parse(&bytes).expect("stock japanese object file");
        assert_eq!(file.encoding, freya_nle_core::exo::TextEncoding::ShiftJis);
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            1,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.clips.len(), 3);
        for (clip, expected) in outcome.clips.iter().zip(["video", "image", "audio"]) {
            assert_eq!(clip.clip_type, expected, "the media object translated");
            let effect = clip
                .effects
                .iter()
                .find(|effect| effect.id == expected)
                .unwrap_or_else(|| panic!("{expected} effect translated"));
            let key = if expected == "audio" {
                "source"
            } else {
                "path"
            };
            assert_eq!(effect.params[key], Value::from("C:\\a.png"));
        }
        assert_eq!(
            outcome.report.placeholders, 0,
            "nothing had to be preserved"
        );
    }

    #[test]
    fn preserves_script_objects_as_disabled_placeholders() {
        let (catalog, _) = EffectCatalog::load();
        let file = ExoFile::parse(&sample()).expect("sample object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            10,
            ImportPlacement::default(),
        );
        let script = &outcome.clips[1];
        assert_eq!(script.clip_type, "exo.自定义物件");
        // The script object has no drawing filter, so it stays a two-effect clip: only the
        // object placeholder, with no transform invented for it.
        assert_eq!(script.effects.len(), 1);
        let placeholder = &script.effects[0];
        assert_eq!(placeholder.id, PLACEHOLDER_ID);
        assert!(!placeholder.enabled);
        assert_eq!(placeholder.params["exoScript"], Value::from("uf_easing"));
        assert_eq!(
            placeholder.params["exoScriptParameter"],
            Value::from("local P_VIEW=1;")
        );
        assert_eq!(
            placeholder.params["exoTracks"]["track0"],
            Value::from("0.00")
        );
        assert_eq!(placeholder.params["exoChecks"]["check0"], Value::from("1"));
        assert_eq!(outcome.report.placeholders, 1);
    }

    /// A script catalog built from a temp package whose `script/` folder holds the entry the
    /// sample object names.
    fn sample_script_catalog() -> (ScriptCatalog, tempfile::TempDir) {
        let package = tempfile::tempdir().unwrap();
        std::fs::create_dir(package.path().join("script")).unwrap();
        // The custom object resolves the .obj, not the companion animation or motion.
        std::fs::write(
            package.path().join("script").join("uf_easing.obj"),
            "@设定\r\n--track0:E序号,1,99999999,1,1\r\n--track1:连接点,-99,99,0,0.01\r\n--check0:结合,0\r\nobj.ox=0\r\n",
        )
        .unwrap();
        // @缓动TRA.tra defines power-curve motions the exact table cannot name.
        std::fs::write(
            package.path().join("script").join("@缓动TRA.tra"),
            "@缓动S\r\n--param:2\r\nlocal index,ratio = math.modf(obj.getpoint(\"index\"))\r\nlocal st = obj.getpoint(index)\r\nlocal ed = obj.getpoint(index+1)\r\nif(ratio<=0.5) then\r\n  return st + (ed-st)*(2*ratio)^obj.getpoint(\"param\")/2\r\nelse\r\n  return st + (ed-st)*((1-(1-(ratio-0.5)*2)^obj.getpoint(\"param\"))/2+0.5)\r\nend\r\n",
        )
        .unwrap();
        let catalog = crate::script_catalog::ScriptCatalog::scan(package.path());
        (catalog, package)
    }

    #[test]
    fn an_unavailable_package_is_reported_even_without_registered_scripts() {
        let package = tempfile::tempdir().unwrap();
        let root = package.path().join("missing-package");
        let path = package.path().join("settings.json");
        std::fs::write(&path, json!({"aviutlPackageRoot": root}).to_string()).unwrap();
        let (settings, _) = crate::settings::SettingsStore::load_from(path, Map::new());
        let scripts = crate::script_catalog::catalog_from_settings(&settings).unwrap();
        assert_eq!(scripts.file_count(), 0);
        let (catalog, _) = EffectCatalog::load();
        let outcome = plan_import_with_scripts(
            &ExoFile::parse(&sample()).unwrap(),
            &scene(),
            &empty_project(),
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        );
        assert!(outcome.report.notes[0].contains("directory access error"));
        assert!(outcome.report.notes[0].contains("missing-package"));
        assert_eq!(
            outcome.clips[1].effects[0].params["exoTracks"]["track0"],
            "0.00"
        );

        // An accessible package without an optional script folder is not an error.
        std::fs::create_dir(root).unwrap();
        assert!(crate::script_catalog::catalog_from_settings(&settings).is_none());
    }

    #[test]
    fn a_resolved_script_gives_placeholders_real_labels_and_ranges() {
        let (catalog, _) = EffectCatalog::load();
        let (scripts, _package) = sample_script_catalog();
        let file = ExoFile::parse(&sample()).expect("sample object file");
        let outcome = plan_import_with_scripts(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            Some(&scripts),
            10,
            ImportPlacement::default(),
        );
        let script = &outcome.clips[1];
        let placeholder = &script.effects[0];
        // The entry's parameter model rides along on the placeholder.
        let described = placeholder
            .params
            .get("exoScriptParams")
            .and_then(Value::as_array)
            .expect("the script entry's parameters are preserved");
        let first = described[0].as_object().unwrap();
        assert_eq!(first["name"], Value::from("track0"));
        assert_eq!(first["label"], Value::from("E序号"));
        assert_eq!(first["min"], Value::from(1.0));
        assert_eq!(first["max"], Value::from(99_999_999.0));
        assert_eq!(first["default"], Value::from(1.0));
        assert_eq!(first["step"], Value::from(1.0));
        // The second track declares scale 1 and a 0.01 step; both survived.
        let second = described[1].as_object().unwrap();
        assert_eq!(second["name"], Value::from("track1"));
        assert_eq!(second["step"], Value::from(0.01));
        // The check carries its default as a boolean.
        let check = described[2].as_object().unwrap();
        assert_eq!(check["name"], Value::from("check0"));
        assert_eq!(check["label"], Value::from("结合"));
        assert_eq!(check["kind"], Value::from("check"));
        assert_eq!(check["default"], Value::Bool(false));
        // The raw values the object file carried are untouched.
        assert_eq!(
            placeholder.params["exoTracks"]["track0"],
            Value::from("0.00")
        );
    }

    #[test]
    fn script_source_limits_preserve_excess_objects_and_effects() {
        let package = tempfile::tempdir().unwrap();
        let body = "-".repeat(MAX_SCRIPT_BODY_BYTES);
        std::fs::write(package.path().join("full.obj"), &body).unwrap();
        std::fs::write(package.path().join("over.anm"), format!("{body}\n")).unwrap();
        let scripts = ScriptCatalog::scan(package.path());
        let fits = SCRIPT_SOURCE_BUDGET / MAX_SCRIPT_BODY_BYTES;
        let mut data = "[exedit]\n".to_owned();
        for i in 0..=fits {
            data.push_str(&format!("[{i}]\nstart={f}\nend={f}\nlayer=1\n[{i}.0]\n_name=カスタムオブジェクト\nname=full\ntrack0=12\n", f=i+1));
            if i == 0 {
                data.push_str("[0.1]\n_name=アニメーション効果\nname=over\ncheck0=1\n");
            }
        }
        let file = ExoFile::parse(data.as_bytes()).unwrap();
        let (catalog, _) = EffectCatalog::load();
        let outcome = plan_import_with_scripts(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.report.scripts, fits);
        assert_eq!(outcome.report.placeholders, 2);
        let notes = outcome.report.notes.join(" ");
        assert!(
            notes.contains("script body limit") && notes.contains("aggregate script source budget")
        );
        let placeholders: Vec<_> = outcome
            .clips
            .iter()
            .flat_map(|c| &c.effects)
            .filter(|e| e.id == PLACEHOLDER_ID)
            .collect();
        assert_eq!(placeholders.len(), 2);
        assert!(
            placeholders
                .iter()
                .all(|e| !e.enabled && !e.params.contains_key("scriptBody"))
        );
        assert_eq!(placeholders[0].params["exoChecks"]["check0"], "1");
        assert_eq!(placeholders[1].params["exoTracks"]["track0"], "12");
    }

    #[test]
    fn enabled_animation_takes_priority_over_earlier_disabled_objects() {
        let package = tempfile::tempdir().unwrap();
        std::fs::write(
            package.path().join("full.obj"),
            "-".repeat(MAX_SCRIPT_BODY_BYTES),
        )
        .unwrap();
        std::fs::write(package.path().join("move.anm"), "obj.ox=2").unwrap();
        let scripts = ScriptCatalog::scan(package.path());
        let count = SCRIPT_SOURCE_BUDGET / MAX_SCRIPT_BODY_BYTES;
        let mut data = "[exedit]\n".to_owned();
        for i in 0..count {
            data.push_str(&format!("[{i}]\nstart={f}\nend={f}\nlayer=1\n[{i}.0]\n_name=カスタムオブジェクト\nname=full\n_disable=1\ntrack0=12\n", f=i+1));
        }
        data.push_str(&format!(
            "[{}.1]\n_name=アニメーション効果\nname=move\n",
            count - 1
        ));
        let file = ExoFile::parse(data.as_bytes()).unwrap();
        let (catalog, _) = EffectCatalog::load();
        let outcome = plan_import_with_scripts(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.report.placeholders, 1);
        assert_eq!(outcome.report.scripts, 1);
        assert_eq!(outcome.report.disabled_scripts, count - 1);
        assert!(outcome.report.summary().contains("1 enabled ExEdit script"));
        let last = &outcome.clips.last().unwrap().effects;
        assert_eq!(last[0].params["scriptBody"], "obj.ox=2");
        assert!(last[0].enabled);
        assert_eq!(last[1].id, PLACEHOLDER_ID);
        assert_eq!(last[1].params["exoTracks"]["track0"], "12");
        assert!(!last[1].enabled);
    }

    #[test]
    fn classic_single_control_parameters_reach_the_script_as_typed_values() {
        use freya_nle_core::exo::ScriptFile;
        let compose = |declaration: &str, key: &str, value: &str| {
            let script =
                ScriptFile::parse(format!("@example\n--{declaration}\nobj.draw()").as_bytes());
            let filter = ExoFilter::new([(key.into(), value.into())]);
            compose_dialog(&script.entries[0], &filter)
        };
        for (key, value, expected) in [
            ("param", "", "color=0x001122"),
            ("param", "local color=0x00ff00;", "color=0x00ff00"),
            ("param", "color=255;", "color=0x0000ff"),
            ("color", "010203", "color=0x010203"),
            ("param", "color=fn()", "color=0x001122"),
        ] {
            assert_eq!(
                compose("color:0x001122", key, value).as_deref(),
                Some(expected)
            );
        }
        assert_eq!(
            compose("file:", "param", r#"local file="a;b.png";"#).as_deref(),
            Some(r#"file="a;b.png""#)
        );
        assert_eq!(
            compose("file:", "file", r#"C:\x\a"b.png"#).as_deref(),
            Some(r#"file="C:\\x\\a\"b.png""#)
        );
        assert_eq!(compose("file:", "param", "file=fn()").as_deref(), None);
        assert_eq!(
            compose("param:dx=10;dy=20;bad=f()", "param", "local dx=-5;obj.x=7").as_deref(),
            Some("dx=-5;\ndy=20")
        );
    }

    #[test]
    fn dialog_defaults_exclude_computed_values() {
        assert_eq!(literal_default("nil"), Some("nil".to_owned()));
        assert_eq!(literal_default(" NIL "), Some("nil".to_owned()));
        for value in [
            "{fn()}",
            "{1 + 2}",
            "{[key]=1}",
            "{}, {}",
            "{}; call()",
            "'a' .. 'b'",
        ] {
            assert_eq!(literal_default(value), None, "{value}");
        }
    }

    #[test]
    fn declared_defaults_and_stored_dialog_strings_reach_lua() {
        let package = tempfile::tempdir().unwrap();
        std::fs::write(
            package.path().join("settings.obj"),
            r#"--track0:Size,1,100,20
--check0:Visible,1
--dialog:Artist's style,style=plain;Title,title="default";Options,options={1;2};Size,size={1;2;bounds={min=-4;max=5};[4]="a;b"}
--dialog:A,a={} -- note
--dialog:B,b=2
--dialog:C,c=nil
assert(type(a) == "table" and b == 2 and c == nil)
assert(style == "plain" and title == "a;b" and options[2] == "c;d")
assert(size[2] == 2 and size.bounds.min == -4 and size[4] == "a;b")
assert(obj.track0 == 20 and obj.check0 and obj.layer == 1)
"#,
        )
        .unwrap();
        let scripts = ScriptCatalog::scan(package.path());
        let file = ExoFile::parse("[exedit]\n[0]\nstart=1\nend=30\nlayer=1\n[0.0]\n_name=カスタムオブジェクト\nname=settings\ncheck0=invalid\nparam=title=\"a;b\";options={1;[=[c;d]=]}\n".as_bytes()).unwrap();
        let (catalog, _) = EffectCatalog::load();
        let mut document = empty_project();
        document.clips = plan_import_with_scripts(
            &file,
            &scene(),
            &document,
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        )
        .clips;
        let mut plan =
            freya_nle_core::api::SceneRenderPlan::from_document(&document, document.scenes[0].id)
                .unwrap();
        let dialog = &document.clips[0].effects[0].params["scriptDialog"];
        assert!(
            dialog.as_str().is_some_and(|value| value.contains("c=nil")),
            "{dialog}"
        );
        assert!(
            !dialog
                .as_str()
                .is_some_and(|value| value.contains("c=\"nil\""))
        );
        let frame = plan.evaluate(0);
        frame.layers[0]
            .script
            .as_ref()
            .unwrap()
            .evaluate(&Default::default())
            .unwrap();
    }

    #[test]
    fn an_import_bounds_repeated_descriptions_without_losing_raw_values() {
        let package = tempfile::tempdir().unwrap();
        let label = "x".repeat(SCRIPT_METADATA_BUDGET / 40);
        std::fs::write(
            package.path().join("large.obj"),
            format!("--track0:{label},0,100,10\n--check0:Enabled,0\n"),
        )
        .unwrap();
        let scripts = ScriptCatalog::scan(package.path());
        let mut data = "[exedit]\n".to_owned();
        for index in 0..8 {
            data.push_str(&format!(
                "[{index}]\nstart={frame}\nend={frame}\nlayer=1\n[{index}.0]\n_name=カスタムオブジェクト\nname=large\ntrack0=12.5\ncheck0=1\n",
                frame = index + 1,
            ));
        }
        let file = ExoFile::parse(data.as_bytes()).unwrap();
        let (catalog, _) = EffectCatalog::load();
        let outcome = plan_import_with_scripts(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        );
        // The objects run as ExEdit scripts now, and the description budget still
        // bounds their metadata without losing any raw value.
        assert_eq!(outcome.report.scripts, 8);
        assert_eq!(outcome.report.placeholders, 0);
        assert!(outcome.report.notes[0].contains("omitted from 2 script-backed item(s)"));
        for (index, clip) in outcome.clips.iter().enumerate() {
            assert_eq!(clip.clip_type, "aviutl_script");
            let params = &clip.effects[0].params;
            assert_eq!(params.contains_key("exoScriptParams"), index < 6);
            assert!(params.contains_key("scriptBody"));
            assert_eq!(params["exoTracks"]["track0"], "12.5");
            assert_eq!(params["exoChecks"]["check0"], "1");
        }
    }

    #[test]
    fn nameless_builtin_animation_resolves_through_the_exedit_anm_index() {
        let package = tempfile::tempdir().unwrap();
        std::fs::write(
            package.path().join("exedit.anm"),
            "@颤动\n--track0:幅度,0,500,5\nobj.ox = obj.ox + obj.track0\n",
        )
        .unwrap();
        let scripts = ScriptCatalog::scan(package.path());
        let data = "[exedit]\nwidth=640\nheight=360\nrate=30\nscale=1\nlength=60\n\
                    [0]\nstart=1\nend=30\nlayer=1\n\
                    [0.0]\n_name=テキスト\ntext=4F4D4F4D\nsize=2\n\
                    [0.1]\n_name=アニメーション効果\ntype=0\nfilter=0\ntrack0=12,12,1\n\
                    [0.2]\n_name=標準描画\nX=0.0\nY=0.0\n";
        let file = ExoFile::parse(data.as_bytes()).unwrap();
        let (catalog, _) = EffectCatalog::load();
        let outcome = plan_import_with_scripts(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.report.scripts, 1);
        let effect = outcome.clips[0]
            .effects
            .iter()
            .find(|effect| effect.id == "aviutl_anm_script")
            .expect("the built-in animation resolves by its index");
        assert!(effect.enabled);
        assert!(
            effect.params["scriptBody"]
                .as_str()
                .is_some_and(|body| body.contains("obj.ox = obj.ox + obj.track0"))
        );
    }

    #[test]
    fn a_resolvable_animation_effect_imports_as_a_running_script_effect() {
        let package = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(package.path().join("script")).unwrap();
        std::fs::write(
            package.path().join("script/zoom.anm"),
            "--track0:倍率,0,400,100\nassert(getoption('track_mode',0)==1 and getoption('track_mode',1)==5)\nassert(getvalue(0,0,0)==150 and getvalue(0,-1/obj.framerate,-1)==206)\nobj.zoom = obj.track0 / 100\n",
        )
        .unwrap();
        let scripts = ScriptCatalog::scan(package.path());
        let data = "[exedit]\nwidth=640\nheight=360\nrate=30\nscale=1\nlength=60\n\
                    [0]\nstart=1\nend=30\nlayer=1\n\
                    [0.0]\n_name=テキスト\ntext=4F4D4F4D\nsize=2\n\
                    [0.1]\n_name=アニメーション効果\nname=zoom\ntrack0=150,208,1\ntrack1=3,3,37\n\
                    [0.2]\n_name=標準描画\nX=0.0\nY=0.0\n";
        let file = ExoFile::parse(data.as_bytes()).unwrap();
        let (catalog, _) = EffectCatalog::load();
        let outcome = plan_import_with_scripts(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.report.scripts, 1);
        let clip = &outcome.clips[0];
        // The text object keeps its own translation; the animation script takes its
        // stack position between the object and the standard drawing.
        let ids: Vec<&str> = clip
            .effects
            .iter()
            .map(|effect| effect.id.as_str())
            .collect();
        assert_eq!(ids, ["transform", "aviutl_anm_script", "text"]);
        let anm = clip
            .effects
            .iter()
            .find(|effect| effect.id == "aviutl_anm_script")
            .expect("animation script effect");
        assert_eq!(anm.params["exoTracks"]["track0"], "150,208,1");
        assert!(
            anm.params["scriptBody"]
                .as_str()
                .is_some_and(|body| body.contains("obj.zoom"))
        );

        // One bake folds the mutation: the scale at frame four is 150 + 4 × 2.
        let mut document = empty_project();
        document.clips = outcome.clips.clone();
        let mut plan =
            freya_nle_core::api::SceneRenderPlan::from_document(&document, document.scenes[0].id)
                .expect("scene exists");
        let frame = plan.evaluate(4);
        let layer = frame.layers.first().expect("clip is active");
        assert!((layer.transform.scale_percent - 158.0).abs() < 1e-6);
    }

    #[test]
    fn a_resolvable_custom_object_imports_as_a_running_script_clip() {
        use freya_nle_core::api::SceneRenderPlan;
        let package = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(package.path().join("script")).unwrap();
        std::fs::write(
            package.path().join("script/dot.obj"),
            "--track0:半径,0,100,20\n--color:0x123456\nassert(getoption('track_mode')==1 and getvalue(0,0,-1)==73)\nobj.load(\"figure\",\"円\",color,obj.track0)\nobj.draw()\n",
        )
        .unwrap();
        let scripts = ScriptCatalog::scan(package.path());
        let data = "[exedit]\nwidth=640\nheight=360\nrate=30\nscale=1\nlength=60\n\
                    [0]\nstart=1\nend=30\nlayer=2\n\
                    [0.0]\n_name=カスタムオブジェクト\nname=dot\ntrack0=15,73,1\ncheck0=100\nparam=color=0xff0000;\n\
                    [0.1]\n_name=標準描画\nX=10.0\nY=20.0\n";
        let file = ExoFile::parse(data.as_bytes()).unwrap();
        let (catalog, _) = EffectCatalog::load();
        let outcome = plan_import_with_scripts(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.report.scripts, 1);
        assert_eq!(outcome.report.placeholders, 0);
        let clip = &outcome.clips[0];
        assert_eq!(clip.clip_type, "aviutl_script");
        // The standard drawing still places the object: the transform leads the stack
        // and the script effect follows it.
        assert_eq!(clip.effects[0].id, "transform");
        assert_eq!(clip.effects[1].id, "aviutl_script");
        assert_eq!(clip.effects[1].params["exoTracks"]["track0"], "15,73,1");
        assert_eq!(clip.effects[1].params["check0"], true);
        assert_eq!(clip.effects[1].params["exoChecks"]["check0"], "100");
        // The flat, typed value sits beside the raw one: the standard editor writes
        // these, which is also what the bake reads first.
        assert_eq!(clip.effects[1].params["track0"], 15.0);

        // The bake carries the script with the clip's timing, and one evaluation of
        // the imported body draws the figure with the file's track value.
        let mut document = empty_project();
        document.clips = outcome.clips.clone();
        let mut plan =
            SceneRenderPlan::from_document(&document, document.scenes[0].id).expect("scene exists");
        let frame = plan.evaluate(5);
        let layer = frame.layers.first().expect("script clip is active");
        assert!((layer.transform.x - 10.0).abs() < 1e-6);
        let script = layer.script.as_ref().expect("script plan");
        assert_eq!((script.frame, script.totalframe), (5, 30));
        assert_eq!(script.tracks, [("track0".to_owned(), 25.0)]);
        assert_eq!(script.checks, [("check0".to_owned(), true)]);
        let output = script
            .evaluate(&freya_nle_core::exo::ScriptDrawBudget::default())
            .expect("the imported script evaluates");
        assert_eq!(output.draws.len(), 1);
        assert_eq!(
            output.draws[0].resource,
            Some(freya_nle_core::exo::ScriptResource::Figure {
                name: "円".into(),
                color: Some(0xff0000),
                size: 25.0,
                line: 0.0,
                round: false,
                aspect: 0.0,
            })
        );
    }

    #[test]
    fn without_a_script_catalog_placeholders_keep_the_previous_shape() {
        let (catalog, _) = EffectCatalog::load();
        let file = ExoFile::parse(&sample()).expect("sample object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            10,
            ImportPlacement::default(),
        );
        let placeholder = &outcome.clips[1].effects[0];
        assert!(
            !placeholder.params.contains_key("exoScriptParams"),
            "no catalog was supplied, so no script metadata should appear"
        );
        assert_eq!(
            placeholder.params["exoTracks"]["track0"],
            Value::from("0.00")
        );
    }

    /// The sample's X track uses a uf_easing motion with parameter 16, which the exact table
    /// resolves; a 缓动S motion from the catalog's `.tra` file goes through the evaluator.
    #[test]
    fn an_unmappable_motion_bakes_the_scripts_curve_into_keyframes() {
        let (catalog, _) = EffectCatalog::load();
        let (scripts, _package) = sample_script_catalog();
        // One transform whose X runs 0→100 under 缓动S.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1280\r\nheight=720\r\nrate=30\r\nscale=100\r\nlength=120\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n[0]\r\nstart=1\r\nend=31\r\nlayer=1\r\n",
        );
        bytes.extend_from_slice(b"[0.0]\r\n_name=");
        bytes.extend_from_slice(&[0xb1, 0xea, 0xd7, 0xbc, 0xca, 0xf4, 0xd0, 0xd4]); // 标准属性
        bytes.extend_from_slice(b"\r\nX=0.0,100.0,5@");
        bytes.extend_from_slice(&[0xbb, 0xba, 0xb6, 0xaf, 0x53]); // 缓动S
        bytes.extend_from_slice(b"@");
        bytes.extend_from_slice(&[0xbb, 0xba, 0xb6, 0xaf, 0x54, 0x52, 0x41]); // 缓动TRA
        bytes.extend_from_slice(b",2\r\nY=0.0\r\nZ=0.0\r\nblend=0\r\n");
        let file = ExoFile::parse(&bytes).expect("object file parses");

        let outcome = plan_import_with_scripts(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        );
        let transform = &outcome.clips[0].effects[0];
        assert_eq!(transform.id, "transform");
        let track = &transform.keyframes.as_ref().expect("keyframes")["x"];
        // The evaluator samples the entry; the bake writes one point per sample position.
        let points = track["points"].as_array().expect("baked points");
        assert!(
            points.len() > 10,
            "the curve was baked, not reduced to two points: {} points",
            points.len()
        );
        assert_eq!(track["start"]["value"], Value::from(0.0));
        // There is exactly one point at every visible frame after the start.
        let last = points.last().unwrap();
        assert_eq!(last["frame"], Value::from(30));
        assert_eq!(points.len(), 30);
        assert_eq!(
            last["value"],
            number(100.0 * (1.0 - 2.0 / 31.0_f64.powi(2)))
        );
        // 缓动S with param 2 is symmetric around the midpoint: at the half-way frame the
        // value sits at 50 (within the sampling step).
        let midpoint = points
            .iter()
            .find(|point| point["frame"].as_i64() == Some(15))
            .expect("a point at the half-way frame");
        let value = midpoint["value"].as_f64().expect("numeric");
        assert!(
            (value - 50.0 * (30.0 / 31.0_f64).powi(2)).abs() < 1e-9,
            "the S-curve passes through the midpoint: {value}"
        );
        // The motion is marked as evaluated so the report and the UI can say so.
        assert_eq!(
            last["options"]["exoMotionEvaluated"],
            Value::Bool(true),
            "options: {last}"
        );
    }

    #[test]
    fn a_short_motion_uses_package_code_page_and_exedit_units_before_mapping() {
        use crate::settings::SettingsStore;
        use freya_nle_core::api::evaluate_keyframe_track;
        let package = tempfile::tempdir().unwrap();
        let script = package.path().join("script");
        let addon = script.join("addon");
        std::fs::create_dir_all(&addon).unwrap();
        std::fs::write(script.join("math_helper.lua"), "error('wrong module')\n").unwrap();
        std::fs::write(
            addon.join("math_helper.lua"),
            "return {delta = require('timing.delta')['振幅']}\n",
        )
        .unwrap();
        std::fs::create_dir(script.join("timing")).unwrap();
        std::fs::write(
            script.join("timing/delta.lua"),
            // The key is `振幅` in CP932; it would be misread as GBK without the setting.
            b"assert(not io and not os and not loadfile and not dofile)\nreturn {['\x90\x55\x95\x9d'] = 20}\n",
        )
        .unwrap();
        std::fs::write(addon.join("curve.tra"), b"@\x90\x55\x95\x9d\n--param:2\nlocal n = require('math_helper').delta\nreturn obj.getpoint(0) + n * obj.getpoint('param') * obj.getpoint('time')\n").unwrap();
        let settings_file = package.path().join("settings.json");
        std::fs::write(
            &settings_file,
            json!({
                "aviutlPackageRoot": package.path(),
                "aviutlPackageCodePage": 932,
            })
            .to_string(),
        )
        .unwrap();
        let (settings, _) = SettingsStore::load_from(settings_file, Map::new());
        let scripts = crate::script_catalog::catalog_from_settings(&settings).unwrap();
        let (catalog, _) = EffectCatalog::load();
        // 4-frame overlay, whose endpoints are both 20% transparency. The Lua result
        // is not constant, and its source values are in percent, not Freya opacity.
        let data = "[exedit]\nrate=20000\nscale=1000\n[0]\nstart=1\nend=4\nlayer=1\n[0.0]\n_name=図形\n[0.1]\n_name=標準描画\n透明度=20,20,15@振幅@curve\n";
        let file = ExoFile::parse(data.as_bytes()).unwrap();
        let outcome = plan_import_with_scripts(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        );
        let effect = &outcome.clips[0].effects[0];
        let track = effect
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get("opacity"));
        assert!(
            track.is_some(),
            "motion was not baked: {:?}",
            outcome.report.notes
        );
        let expected = [0.8, 0.78, 0.76, 0.74];
        for (frame, expected) in expected.into_iter().enumerate() {
            let actual = evaluate_keyframe_track(track, &effect.params["opacity"], 4, frame as i32)
                .as_f64()
                .unwrap();
            assert!((actual - expected).abs() < 1e-9, "frame {frame}: {actual}");
        }
        assert_eq!(track.unwrap()["points"].as_array().unwrap().len(), 3);
        assert_eq!(effect.params["exo_透明度"], "20,20,15@振幅@curve");
    }

    #[test]
    fn script_motions_on_all_midpoint_sections_keep_the_source_and_fall_back() {
        let package = tempfile::tempdir().unwrap();
        std::fs::write(
            package.path().join("curve.tra"),
            "return obj.getpoint('num') * 10\n",
        )
        .unwrap();
        let (catalog, _) = EffectCatalog::load();
        let scripts = ScriptCatalog::scan(package.path());
        let first = "[0]\nstart=1\nend=3\nlayer=1\n[0.0]\n_name=図形\n[0.1]\n_name=標準描画\nX=0,10,15@curve@curve\n";
        let second = "[1]\nstart=4\nend=6\nlayer=1\nchain=1\n[1.0]\n_name=図形\n[1.1]\n_name=標準描画\nX=10,30,15@curve@curve\n";
        let file = ExoFile::parse(format!("[exedit]\n{first}{second}").as_bytes()).unwrap();
        let outcome = plan_import_with_scripts(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        );
        for (clip, expected) in outcome.clips.iter().zip([0.0, 10.0]) {
            let effect = &clip.effects[0];
            assert_eq!(effect.params["x"], number(expected));
            let options = &effect.keyframes.as_ref().unwrap()["x"]["points"][0]["options"];
            assert_eq!(options["exoMotion"], "15@curve@curve");
            assert!(options.get("exoMotionEvaluated").is_none());
        }
        assert!(
            outcome
                .report
                .notes
                .iter()
                .any(|note| note.starts_with("2 ExEdit script motion"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_module_symlink_outside_the_package_falls_back_without_loading_it() {
        let package = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let script = package.path().join("script");
        std::fs::create_dir(&script).unwrap();
        let outside_module = outside.path().join("unavailable.lua");
        std::fs::write(&outside_module, "return 97\n").unwrap();
        std::os::unix::fs::symlink(outside_module, script.join("unavailable.lua")).unwrap();
        std::fs::write(
            script.join("curve.tra"),
            "@motion\nreturn require('unavailable')\n",
        )
        .unwrap();
        let scripts = ScriptCatalog::scan(package.path());
        let (catalog, _) = EffectCatalog::load();
        let file = ExoFile::parse("[exedit]\n[0]\nstart=1\nend=3\nlayer=1\n[0.0]\n_name=図形\n[0.1]\n_name=標準描画\nX=0,10,15@motion@curve\n".as_bytes()).unwrap();
        let outcome = plan_import_with_scripts(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        );
        let track = &outcome.clips[0].effects[0].keyframes.as_ref().unwrap()["x"];
        assert_eq!(track["start"]["value"], number(0.0));
        assert_eq!(track["points"][0]["value"], number(10.0));
        assert_eq!(
            track["points"][0]["options"]["exoMotionEvaluated"],
            Value::Null
        );
        assert!(
            outcome
                .report
                .notes
                .iter()
                .any(|note| note.contains("imported with fallback interpolation"))
        );
    }

    #[test]
    fn applies_the_requested_frame_and_layer_offset() {
        let (catalog, _) = EffectCatalog::load();
        let file = ExoFile::parse(&sample()).expect("sample object file");
        let placement = ImportPlacement {
            frame_offset: 25,
            layer_offset: 4,
            maximum_layers: 8,
        };
        let outcome = plan_import(&file, &scene(), &empty_project(), &catalog, 1, placement);
        assert_eq!(outcome.clips[0].start, 35);
        assert_eq!(outcome.clips[0].layer, 6);
        assert_eq!(outcome.clips[1].layer, 4);
    }

    /// The sample file's first object sits on layer 3 (0-based 2) from frame 10 to 40.
    #[test]
    fn an_import_that_would_land_on_an_existing_object_moves_forward() {
        let (catalog, _) = EffectCatalog::load();
        let mut project = empty_project();
        project.clips.push(ClipDocument {
            id: 900,
            scene_id: project.scenes[0].id,
            clip_type: "text".to_owned(),
            start: 0,
            duration: 25,
            layer: 2,
            clip_by_upper_object: false,
            group: None,
            params: Map::new(),
            audio_plugins: Vec::new(),
            effects: Vec::new(),
            extra: Default::default(),
        });
        let file = ExoFile::parse(&sample()).expect("sample object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &project,
            &catalog,
            10,
            ImportPlacement::default(),
        );

        // The obstacle ends at frame 25, so the block moves 15 frames: the text object starts
        // at 10 and has to clear frame 25.
        assert_eq!(outcome.clips[0].start, 25);
        assert_eq!(
            outcome.clips[1].start, 15,
            "the whole file keeps its internal layout"
        );
        assert!(
            outcome
                .report
                .notes
                .iter()
                .any(|note| note.contains("moved")),
            "{:?}",
            outcome.report.notes
        );
    }

    #[test]
    fn an_import_onto_free_space_does_not_move() {
        let (catalog, _) = EffectCatalog::load();
        let file = ExoFile::parse(&sample()).expect("sample object file");
        let outcome = plan_import(
            &file,
            &scene(),
            &empty_project(),
            &catalog,
            10,
            ImportPlacement::default(),
        );
        assert_eq!(outcome.clips[0].start, 10);
        assert!(
            !outcome
                .report
                .notes
                .iter()
                .any(|note| note.contains("moved")),
            "{:?}",
            outcome.report.notes
        );
    }
}
