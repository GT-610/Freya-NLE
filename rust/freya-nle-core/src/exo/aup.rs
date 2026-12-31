//! AviUtl project files (`.aup`).
//!
//! A project file is AviUtl's own container, not an object file. It starts with a
//! fixed header, then an `EditHandle` that carries the project settings and the
//! per-frame editing state, then one `FilterProject` chunk for every plugin that
//! saved data. ExEdit saves its timeline into one of those chunks as a binary
//! object list — the text an object file (`.exo`) uses never appears in it.
//!
//! This module reads the container and converts one scene of the ExEdit chunk into
//! the [`ExoFile`] representation the object-file importer already understands, so a
//! project and an object file share one translation path. The binary layout follows
//! AupDotNet's reading of AviUtl ProjectFile 0.18 and ExEdit 0.92
//! (<https://github.com/karoterra/AupDotNet>), cross-checked against a project saved
//! by the Chinese translation pack: the container, the edit handle, the scene and
//! effect tables, and the object records all parse to the byte.
//!
//! Frames, layers and scenes are stored 0-based here; the object model this module
//! produces is 1-based like an object file, so the conversion adds one. Effects are
//! stored as numeric trackbar and checkbox slots plus an extended-data blob; the slot
//! names live only in ExEdit, so [`super::aup_effects`] supplies them, and anything
//! that table does not describe keeps its display name and imports as a placeholder.

use std::collections::HashSet;
use std::ops::Deref;
use std::sync::Arc;

use super::aup_effects::{EFFECT_DEFINITIONS, EffectDefinition};
use super::encoding::TextEncoding;
use super::{ExoFile, ExoFilter, ExoHeader, ExoObject};

/// The project header. AviUtl also writes it before the filter chunks.
const PROJECT_HEADER: &[u8] = b"AviUtl ProjectFile version 0.18\0";
/// The header in front of each plugin chunk.
const FILTER_HEADER: &[u8] = b"FilterProject 0.1\0";
/// Byte length of an uncompressed `EditHandle`.
const EDIT_HANDLE_SIZE: usize = 0x004c_09e8;
/// Byte length of the uncompressed prefix of the `EditHandle` blob.
const EDIT_HANDLE_PREFIX: usize = 0x20c;
/// An ExEdit project chunk starts with this little-endian signature.
const EXEDIT_SIGNATURE: u32 = 0x4545_3038; // "80EE"
/// Size of a timeline object record before its extended data.
const OBJECT_SIZE: usize = 0x5c8;
/// Size of one effect-type record.
const EFFECT_TYPE_SIZE: usize = 112;
/// Size of one scene record.
const SCENE_SIZE: usize = 220;
/// Size of one layer record.
const LAYER_SIZE: usize = 76;
/// Size of one trackbar-motion script record.
const SCRIPT_SIZE: usize = 128;
/// Slot 0x50 in an object record: the midpoint chain group.
const OBJECT_CHAIN_GROUP: usize = 0x50;
/// The largest project this reader accepts.
pub const MAX_PROJECT_BYTES: usize = 512 << 20;
/// The largest number of objects one project may carry.
pub const MAX_PROJECT_OBJECTS: usize = 100_000;
/// Upper bound on extension strings materialized while converting one scene
/// into the object-file model. Shared ext payloads parse without copying, but
/// unknown-effect hex strings and inherited payloads are owned Strings in
/// `ExoFilter`; charge the worst case (two hex characters per byte) before
/// allocating them. Distinct payloads up to half this budget still convert.
const MAX_MATERIALIZED_EXTENSION_BYTES: usize = 128 << 20;
/// Upper bound on extension strings materialized while converting a whole
/// project. The legacy parser accepted up to `MAX_PROJECT_BYTES` of inherited
/// payload bytes, so allow the worst-case hex expansion of that same payload:
/// two characters per byte. Scenes share this budget instead of each receiving
/// an independent allowance.
pub const MAX_PROJECT_MATERIALIZED_EXTENSION_BYTES: usize = MAX_PROJECT_BYTES.saturating_mul(2);
/// Why a project file could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AupError {
    /// The file does not start with the AviUtl project header.
    NotAProject,
    /// The data ends before a field the format requires.
    Truncated,
    /// A length field points outside the data.
    InvalidLength,
    /// A compressed run would write past its destination.
    Corrupt,
    /// The file has no ExEdit chunk, so there is no timeline to import.
    NoTimeline,
    /// The ExEdit chunk uses a layout this reader does not know.
    Unsupported(&'static str),
    /// The file names more objects, scenes or effects than the limits allow.
    TooLarge,
}

impl std::fmt::Display for AupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAProject => write!(
                formatter,
                "not an AviUtl project file (missing the ProjectFile header)"
            ),
            Self::Truncated => write!(formatter, "the project file ends before its data does"),
            Self::InvalidLength => write!(formatter, "a length in the project file is invalid"),
            Self::Corrupt => write!(formatter, "the project file's compressed data is corrupt"),
            Self::NoTimeline => write!(
                formatter,
                "the project file has no ExEdit timeline (save the project with ExEdit loaded)"
            ),
            Self::Unsupported(reason) => write!(formatter, "unsupported project data: {reason}"),
            Self::TooLarge => write!(
                formatter,
                "the project file holds more data than is supported"
            ),
        }
    }
}

impl std::error::Error for AupError {}

/// The project's BPM grid, as ExEdit stores it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BpmGrid {
    /// Tempo in BPM multiplied by 10,000.
    pub tempo: u32,
    /// Base frame the grid counts from.
    pub offset: u32,
    /// Beats in one measure.
    pub beat: u32,
}

/// A scene as the project stores it.
#[derive(Debug, Clone, Default)]
pub struct AupScene {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// Last frame of the scene, 0-based.
    pub length: u32,
}

/// One layer as the project stores it.
#[derive(Debug, Clone, Default)]
pub struct AupLayer {
    pub index: u32,
    pub scene: u32,
    pub name: String,
    pub hidden: bool,
    pub locked: bool,
}

/// One effect slot definition as the project stores it.
#[derive(Debug, Clone, Default)]
pub struct AupEffectType {
    pub name: String,
    pub trackbars: u32,
    pub checkboxes: u32,
    pub ext_size: u32,
}

/// One trackbar value.
#[derive(Debug, Clone, Copy, Default)]
pub struct AupTrackbar {
    pub current: i32,
    pub next: i32,
    /// ExEdit packs the motion type in the low nibble, the acceleration flags above it,
    /// and the script index in the upper half.
    pub transition: u32,
    pub parameter: i32,
}

#[derive(Debug, Clone, Default)]
pub struct AupExtension {
    blob: Arc<[u8]>,
    start: usize,
    end: usize,
}

impl AupExtension {
    fn from_shared(blob: Arc<[u8]>, start: usize, end: usize) -> Self {
        Self { blob, start, end }
    }
}

impl Deref for AupExtension {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.blob[self.start..self.end]
    }
}

/// One filter effect of an object.
#[derive(Debug, Clone, Default)]
pub struct AupFilter {
    pub type_index: usize,
    pub enabled: bool,
    pub trackbars: Vec<AupTrackbar>,
    pub checkboxes: Vec<i32>,
    pub ext: AupExtension,
}

/// One timeline object.
#[derive(Debug, Clone, Default)]
pub struct AupObject {
    /// 0-based first frame.
    pub start: u32,
    /// 0-based last frame, inclusive.
    pub end: u32,
    /// 0-based layer.
    pub layer: u32,
    /// 0-based scene.
    pub scene: u32,
    pub flags: u32,
    pub group: u32,
    /// Midpoint chain group; `u32::MAX` when the object is not split at a midpoint.
    pub chain_group: u32,
    pub chain: bool,
    pub filters: Vec<AupFilter>,
}

impl AupObject {
    const FLAG_CLIPPING: u32 = 0x100;
    const FLAG_CAMERA: u32 = 0x200;
    const FLAG_MEDIA: u32 = 0x1_0000;
    const FLAG_AUDIO: u32 = 0x2_0000;
    const FLAG_MEDIA_FILTER: u32 = 0x4_0000;
    const FLAG_CONTROL: u32 = 0x8_0000;

    pub fn media(&self) -> bool {
        self.flags & Self::FLAG_MEDIA != 0
    }

    pub fn audio(&self) -> bool {
        self.flags & Self::FLAG_AUDIO != 0
    }

    pub fn clipping(&self) -> bool {
        self.flags & Self::FLAG_CLIPPING != 0
    }

    pub fn camera(&self) -> bool {
        self.flags & Self::FLAG_CAMERA != 0
    }

    pub fn media_filter(&self) -> bool {
        self.flags & Self::FLAG_MEDIA_FILTER != 0
    }

    pub fn control(&self) -> bool {
        self.flags & Self::FLAG_CONTROL != 0
    }
}

/// A parsed project.
#[derive(Debug, Clone)]
pub struct AupProject {
    pub width: i32,
    pub height: i32,
    /// Frame-rate numerator.
    pub rate: i32,
    /// Frame-rate denominator.
    pub scale: i32,
    pub frame_count: u32,
    pub audio_rate: i32,
    pub audio_channels: i32,
    /// Scene being edited when the project was saved.
    pub editing_scene: u32,
    /// The BPM grid when the project enables it.
    pub bpm_grid: Option<BpmGrid>,
    /// Code page the project's text is written in.
    pub encoding: TextEncoding,
    pub scenes: Vec<AupScene>,
    pub layers: Vec<AupLayer>,
    pub effect_types: Vec<AupEffectType>,
    pub objects: Vec<AupObject>,
    /// Names of the project's trackbar-motion scripts, indexed as the effect values are.
    pub motion_scripts: Vec<String>,
}

impl Default for AupProject {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            rate: 30,
            scale: 1,
            frame_count: 0,
            audio_rate: 48_000,
            audio_channels: 2,
            editing_scene: 0,
            bpm_grid: None,
            encoding: TextEncoding::ShiftJis,
            scenes: Vec::new(),
            layers: Vec::new(),
            effect_types: Vec::new(),
            objects: Vec::new(),
            motion_scripts: Vec::new(),
        }
    }
}

impl AupProject {
    /// Frames per second.
    pub fn fps(&self) -> f64 {
        if self.scale > 0 {
            f64::from(self.rate) / f64::from(self.scale)
        } else {
            f64::from(self.rate.max(1))
        }
    }

    /// Every scene the project stores, in file order.
    pub fn scenes(&self) -> &[AupScene] {
        &self.scenes
    }

    /// The objects that belong to one scene, in file order.
    pub fn scene_objects(&self, scene: u32) -> impl Iterator<Item = &AupObject> {
        self.objects
            .iter()
            .filter(move |object| object.scene == scene)
    }

    /// Converts one scene into the object-file model the importer consumes.
    pub fn to_exo_file(&self, scene_index: u32) -> Result<ExoFile, AupError> {
        let mut materialized_budget = MAX_MATERIALIZED_EXTENSION_BYTES;
        self.to_exo_file_with_budget(scene_index, &mut materialized_budget)
    }

    /// Converts one scene while sharing the caller's materialized-extension
    /// budget with any other scenes in the same project import.
    pub fn to_exo_file_with_budget(
        &self,
        scene_index: u32,
        materialized_budget: &mut usize,
    ) -> Result<ExoFile, AupError> {
        let scene = self.scenes.iter().find(|scene| scene.index == scene_index);
        let width = scene
            .map(|scene| scene.width)
            .filter(|width| *width > 0)
            .map_or(self.width.max(1), |width| width as i32);
        let height = scene
            .map(|scene| scene.height)
            .filter(|height| *height > 0)
            .map_or(self.height.max(1), |height| height as i32);
        let length = match scene {
            Some(scene) if scene.length > 0 => scene.length as i32,
            _ => self.frame_count.max(1) as i32,
        };
        let header = ExoHeader {
            width,
            height,
            rate: f64::from(self.rate.max(1)),
            scale: self.scale.max(1),
            length,
            audio_rate: self.audio_rate,
            audio_channels: self.audio_channels,
            alpha: false,
            name: scene
                .map(|scene| scene.name.clone())
                .filter(|name| !name.is_empty()),
            extra: Vec::new(),
        };
        // A project without a scene table (an ExEdit build that predates scenes) still owns
        // its objects; they all belong to the single scene the import creates for it.
        let objects: Vec<&AupObject> = if self.scenes.is_empty() {
            self.objects.iter().collect()
        } else {
            self.scene_objects(scene_index).collect()
        };
        let objects = objects
            .iter()
            .map(|object| self.to_exo_object(object, materialized_budget))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ExoFile {
            encoding: self.encoding,
            header,
            objects,
        })
    }

    /// Converts one object record into the object-file model.
    fn to_exo_object(
        &self,
        object: &AupObject,
        materialized_budget: &mut usize,
    ) -> Result<ExoObject, AupError> {
        // ExEdit writes `overlay=1` for every media or media-filter object, whether or
        // not it is clipped. Clipping travels in its own `clipping` field, so the two
        // must not be folded together.
        let overlay = object.media() || object.media_filter();
        let camera = (object.media() && !object.audio()
            || object.media_filter() && object.control())
        .then_some(object.camera());
        let filters = object
            .filters
            .iter()
            .map(|filter| self.to_exo_filter(filter, materialized_budget))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ExoObject {
            start: object.start as i32 + 1,
            end: object.end as i32 + 1,
            layer: object.layer as i32 + 1,
            group: (object.group != 0).then_some(object.group as i32),
            overlay,
            clipping: object.clipping(),
            camera,
            audio: object.audio(),
            chain: object.chain,
            filters,
            extra: Vec::new(),
        })
    }

    /// Converts one effect. The object-file names come from the effect definition table,
    /// because the project stores only slot numbers.
    fn to_exo_filter(
        &self,
        filter: &AupFilter,
        materialized_budget: &mut usize,
    ) -> Result<ExoFilter, AupError> {
        let Some(effect_type) = self.effect_types.get(filter.type_index) else {
            return Ok(ExoFilter::new(Vec::new()));
        };
        let definition = definition_for(filter.type_index, effect_type);
        if !filter.ext.is_empty() {
            let bytes_per_input = if definition.is_some_and(|definition| {
                matches!(
                    definition.name,
                    "テキスト"
                        | "図形"
                        | "縁取り"
                        | "アニメーション効果"
                        | "カスタムオブジェクト"
                        | "カメラ効果"
                        | "シーンチェンジ"
                )
            }) {
                // Decoded UTF-8 strings can grow to three bytes per input byte;
                // hex-encoded payloads need two characters per byte.
                3
            } else {
                2
            };
            let worst_case = filter.ext.len().saturating_mul(bytes_per_input);
            if worst_case > *materialized_budget {
                return Err(AupError::TooLarge);
            }
            *materialized_budget -= worst_case;
        }
        let mut entries: Vec<(String, String)> = Vec::new();
        entries.push(("_name".to_owned(), effect_type.name.clone()));
        if !filter.enabled {
            entries.push(("_disable".to_owned(), "1".to_owned()));
        }
        if definition.is_none() {
            // Keep the raw slots so a placeholder still carries the values it could not
            // name. The indexed keys deliberately cannot collide with a real parameter.
            for (index, trackbar) in filter.trackbars.iter().enumerate() {
                entries.push((format!("_track{index}"), self.track_value(*trackbar, 1)));
            }
            for (index, value) in filter.checkboxes.iter().enumerate() {
                entries.push((format!("_check{index}"), value.to_string()));
            }
        }
        if let Some(definition) = definition {
            for (trackbar, (name, scale)) in filter.trackbars.iter().zip(definition.trackbars) {
                entries.push(((*name).to_owned(), self.track_value(*trackbar, *scale)));
            }
            for (value, (name, stores_value)) in filter.checkboxes.iter().zip(definition.checkboxes)
            {
                // A button such as `参照ファイル` owns a slot in the record but never holds a
                // value; writing it would add a parameter the object never had.
                if *stores_value {
                    entries.push(((*name).to_owned(), value.to_string()));
                }
            }
        }
        // Extended data is object-type specific: the text body, a figure's shape, a media
        // path, a scene number, or a script's name and parameter block all live there.
        match definition.map(|definition| definition.name) {
            Some("テキスト") => push_text_entries(&mut entries, &filter.ext, self.encoding),
            Some("図形") => push_figure_entries(&mut entries, &filter.ext, self.encoding),
            Some("縁取り") => push_color_file_entries(&mut entries, &filter.ext, self.encoding),
            Some("シーン" | "シーン(音声)") => {
                push_u32_entry(&mut entries, "scene", &filter.ext)
            }
            Some("標準描画" | "拡張描画") => {
                push_u32_entry(&mut entries, "blend", &filter.ext)
            }
            Some(
                "アニメーション効果" | "カスタムオブジェクト" | "カメラ効果" | "シーンチェンジ",
            ) => push_script_entries(&mut entries, &filter.ext, self.encoding),
            _ => {
                if !filter.ext.is_empty() {
                    entries.push(("_exdata".to_owned(), hex_encode(&filter.ext)));
                }
            }
        }
        Ok(ExoFilter::new(entries))
    }

    /// Formats one trackbar the way an object file stores it:
    /// `current[,next,motion[,parameter]]`.
    fn track_value(&self, trackbar: AupTrackbar, scale: i32) -> String {
        let scale = if scale > 0 { scale } else { 1 };
        let format = |value: i32| match scale {
            100 => format!("{:.2}", f64::from(value) / 100.0),
            10 => format!("{:.1}", f64::from(value) / 10.0),
            _ => value.to_string(),
        };
        let motion = trackbar.transition & 0xf;
        if motion == 0 {
            return format(trackbar.current);
        }
        let mut text = format!("{},{}", format(trackbar.current), format(trackbar.next));
        // Only the motions that carry an acceleration flag keep it in the identifier;
        // ExEdit rewrites `--speed:` firmware to zero for the others, and so does this.
        let keeps_flags = matches!(motion, 1 | 2 | 4 | 7 | 8 | 0xf);
        let encoded = if keeps_flags {
            (trackbar.transition & 0xf0) | motion
        } else {
            motion
        };
        text.push(',');
        text.push_str(&encoded.to_string());
        if motion == 0xf
            && let Some(name) = self
                .motion_scripts
                .get((trackbar.transition >> 16) as usize)
                .filter(|name| !name.is_empty())
        {
            text.push('@');
            text.push_str(name);
        }
        if matches!(motion, 6 | 8 | 0xf) && trackbar.parameter != 0 {
            text.push(',');
            text.push_str(&trackbar.parameter.to_string());
        }
        text
    }
}

/// The definition for one effect slot.
///
/// The slot number is authoritative, because ExEdit registers its effects in a fixed order,
/// but the display name from the file is evidence too: a translation pack translates the
/// name without moving the slot, so a name that does not match the table is expected. The
/// trackbar and checkbox counts are independent of both, so agreement on them is what
/// accepts a translated or re-ordered slot. A last name lookup covers a build that shifted
/// the slots but kept its Japanese names.
fn definition_for(index: usize, effect_type: &AupEffectType) -> Option<&'static EffectDefinition> {
    let counts_match = |definition: &&EffectDefinition| {
        definition.trackbars.len() == effect_type.trackbars as usize
            && definition.checkboxes.len() == effect_type.checkboxes as usize
    };
    // A translated table keeps the Japanese names, so an exact name plus matching slot
    // counts identifies the definition even when the slot order changed.
    if let Some(definition) = EFFECT_DEFINITIONS
        .iter()
        .flatten()
        .find(|definition| definition.name == effect_type.name && counts_match(definition))
    {
        return Some(definition);
    }
    let candidate = EFFECT_DEFINITIONS.get(index).and_then(Option::as_ref);
    if let Some(definition) = candidate
        && (definition.name == effect_type.name || counts_match(&definition))
    {
        return Some(definition);
    }
    EFFECT_DEFINITIONS
        .iter()
        .flatten()
        .find(|definition| definition.name == effect_type.name)
}

fn push_text_entries(entries: &mut Vec<(String, String)>, ext: &[u8], encoding: TextEncoding) {
    if ext.len() < 0x30 {
        return;
    }
    let value = |offset: usize| ext.get(offset).copied().unwrap_or(0);
    let flag = |offset: usize| if value(offset) != 0 { "1" } else { "0" };
    entries.push(("type".to_owned(), value(0).to_string()));
    entries.push(("autoadjust".to_owned(), flag(1).to_owned()));
    entries.push(("soft".to_owned(), flag(2).to_owned()));
    entries.push(("monospace".to_owned(), flag(3).to_owned()));
    entries.push(("align".to_owned(), value(4).to_string()));
    // ExEdit stores the two spacing fields as bytes and writes them as unsigned digits in
    // an object file, so a negative spacing appears as 252 rather than -4. AviUtl's own
    // object files carry the same form.
    entries.push(("spacing_x".to_owned(), value(5).to_string()));
    entries.push(("spacing_y".to_owned(), value(6).to_string()));
    entries.push(("precision".to_owned(), flag(7).to_owned()));
    if let Some(color) = ext.get(8..12).and_then(color_string) {
        entries.push(("color".to_owned(), color));
    }
    if let Some(color) = ext.get(12..16).and_then(color_string) {
        entries.push(("color2".to_owned(), color));
    }
    if let Some(font) = ext
        .get(0x10..0x30)
        .map(c_string)
        .filter(|font| !font.is_empty())
    {
        entries.push(("font".to_owned(), encoding.decode(font)));
    }
    if let Some(text) = ext.get(0x30..0x30 + 2048) {
        // The stored body is UTF-16LE with a NUL terminator; the object file keeps the
        // same bytes, hex encoded, so trimming at the terminator loses nothing.
        let end = text
            .as_chunks::<2>()
            .0
            .iter()
            .position(|pair| pair == &[0, 0])
            .map_or(text.len(), |index| index * 2);
        entries.push(("text".to_owned(), hex_encode(&text[..end])));
    }
}

/// 縁取り stores its edge colour and pattern-image name in extended data.
fn push_color_file_entries(
    entries: &mut Vec<(String, String)>,
    ext: &[u8],
    encoding: TextEncoding,
) {
    if let Some(color) = ext.get(0..4).and_then(color_string) {
        entries.push(("color".to_owned(), color));
    }
    if let Some(file) = ext
        .get(4..260)
        .map(c_string)
        .filter(|file| !file.is_empty())
    {
        entries.push(("file".to_owned(), encoding.decode(file)));
    }
}

fn push_figure_entries(entries: &mut Vec<(String, String)>, ext: &[u8], encoding: TextEncoding) {
    let Some(kind) = ext.get(0..4).and_then(bytes_to_u32) else {
        return;
    };
    entries.push(("type".to_owned(), kind.to_string()));
    if let Some(color) = ext.get(4..8).and_then(color_string) {
        entries.push(("color".to_owned(), color));
    }
    if let Some(name) = ext.get(8..).map(c_string).filter(|name| !name.is_empty()) {
        entries.push(("name".to_owned(), encoding.decode(name)));
    }
}

fn push_u32_entry(entries: &mut Vec<(String, String)>, key: &str, ext: &[u8]) {
    if let Some(value) = ext.get(0..4).and_then(bytes_to_u32) {
        entries.push((key.to_owned(), value.to_string()));
    }
}

/// Script-backed effects keep a type, a script name and a parameter block in their extended
/// data; the two strings sit in fixed 256-byte fields after the four-byte type.
fn push_script_entries(entries: &mut Vec<(String, String)>, ext: &[u8], encoding: TextEncoding) {
    if ext.len() < 4 {
        return;
    }
    // The first four bytes are the script id and its directory filter as two shorts, not
    // one number: the object file writes them as `type` and `filter`.
    let script = |offset: usize| i16::from_le_bytes([ext[offset], ext[offset + 1]]).to_string();
    entries.push(("type".to_owned(), script(0)));
    entries.push(("filter".to_owned(), script(2)));
    if let Some(name) = ext
        .get(4..260)
        .map(c_string)
        .filter(|name| !name.is_empty())
    {
        entries.push(("name".to_owned(), encoding.decode(name)));
    }
    if let Some(parameter) = ext
        .get(260..516)
        .map(c_string)
        .filter(|parameter| !parameter.is_empty())
    {
        entries.push(("param".to_owned(), encoding.decode(parameter)));
    }
}

/// ExEdit stores a colour as three bytes in R, G, B order; the object file writes them
/// as six hex digits in the same order.
fn color_string(bytes: &[u8]) -> Option<String> {
    let [red, green, blue, ..] = bytes else {
        return None;
    };
    Some(format!("{red:02x}{green:02x}{blue:02x}"))
}

fn bytes_to_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn c_string(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    &bytes[..end]
}

fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(DIGITS[(byte >> 4) as usize] as char);
        text.push(DIGITS[(byte & 0xf) as usize] as char);
    }
    text
}

/// A cursor over a project file. Every read is bounds checked, so a truncated or hostile
/// file fails with an error instead of panicking.
struct Cursor<'a> {
    data: &'a [u8],
    offset: usize,
    /// Total bytes this parse may still decompress across every block.
    budget: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            offset: 0,
            budget: MAX_PROJECT_BYTES,
        }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.offset)
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], AupError> {
        let end = self
            .offset
            .checked_add(length)
            .ok_or(AupError::InvalidLength)?;
        if end > self.data.len() {
            return Err(AupError::Truncated);
        }
        let slice = &self.data[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn skip(&mut self, length: usize) -> Result<(), AupError> {
        self.take(length).map(|_| ())
    }

    fn u8(&mut self) -> Result<u8, AupError> {
        Ok(self.take(1)?[0])
    }

    fn i32(&mut self) -> Result<i32, AupError> {
        Ok(i32::from_le_bytes(
            self.take(4)?.try_into().expect("four bytes"),
        ))
    }

    fn u32(&mut self) -> Result<u32, AupError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("four bytes"),
        ))
    }

    /// Reads one compressed AviUtl run into `output`.
    ///
    /// A length byte of 0 is followed by a 24-bit length and literal bytes. A byte with the
    /// high bit set is a repeat: its low seven bits are the count, followed by the byte to
    /// repeat; a zero count means a 24-bit count follows instead. Any other byte is a literal
    /// run of that length.
    fn decompress_into(&mut self, output: &mut [u8]) -> Result<(), AupError> {
        let mut written = 0usize;
        while written < output.len() {
            let size = self.u8()?;
            let repeat = size & 0x80 != 0;
            let length = match (size & 0x7f, repeat) {
                (0, _) => {
                    let bytes = self.take(3)?;
                    usize::from(bytes[0]) | usize::from(bytes[1]) << 8 | usize::from(bytes[2]) << 16
                }
                (length, _) => usize::from(length),
            };
            if length == 0 || length > output.len() - written {
                // A zero run would not advance and would loop forever.
                return Err(AupError::Corrupt);
            }
            if repeat {
                let byte = self.u8()?;
                output[written..written + length].fill(byte);
            } else {
                output[written..written + length].copy_from_slice(self.take(length)?);
            }
            written += length;
        }
        Ok(())
    }

    fn decompress(&mut self, length: usize) -> Result<Vec<u8>, AupError> {
        if length > self.budget {
            return Err(AupError::TooLarge);
        }
        self.budget -= length;
        let mut output = vec![0u8; length];
        self.decompress_into(&mut output)?;
        Ok(output)
    }
}

/// Reads an AviUtl project file.
pub fn parse(data: &[u8]) -> Result<AupProject, AupError> {
    if data.len() > MAX_PROJECT_BYTES {
        return Err(AupError::TooLarge);
    }
    if !data.starts_with(PROJECT_HEADER) {
        return Err(AupError::NotAProject);
    }
    let mut cursor = Cursor::new(&data[PROJECT_HEADER.len()..]);

    if cursor.i32()? as usize != EDIT_HANDLE_SIZE {
        return Err(AupError::Unsupported("edit handle size"));
    }
    let _flag = cursor.u32()?;
    cursor.skip(260 * 2)?;
    let handle = cursor.decompress(EDIT_HANDLE_SIZE - EDIT_HANDLE_PREFIX)?;
    let field = |offset: usize| -> i32 {
        handle
            .get(offset - EDIT_HANDLE_PREFIX..offset - EDIT_HANDLE_PREFIX + 4)
            .map(|bytes| i32::from_le_bytes(bytes.try_into().expect("four bytes")))
            .unwrap_or(0)
    };
    let field_u16 = |offset: usize| -> i16 {
        handle
            .get(offset - EDIT_HANDLE_PREFIX..offset - EDIT_HANDLE_PREFIX + 2)
            .map(|bytes| i16::from_le_bytes(bytes.try_into().expect("two bytes")))
            .unwrap_or(0)
    };
    let mut project = AupProject {
        width: field(0x310),
        height: field(0x314),
        scale: field(0x468),
        rate: field(0x46c),
        audio_channels: i32::from(field_u16(0x3fa)),
        audio_rate: field(0x3fc),
        ..AupProject::default()
    };
    project.frame_count = read_edit_handle_tail(&mut cursor)?.max(1);
    skip_to_footer(&mut cursor)?;

    let mut timeline: Option<Vec<u8>> = None;
    while cursor.remaining() > 0 {
        if cursor.take(FILTER_HEADER.len())? != FILTER_HEADER {
            return Err(AupError::Unsupported("filter project header"));
        }
        let name_length = cursor.i32()?;
        if !(0..=4096).contains(&name_length) {
            return Err(AupError::InvalidLength);
        }
        // The name identifies the plugin that saved the chunk; only ExEdit's payload is
        // imported, and its own statistics are not a reliable way to find it.
        cursor.skip(name_length as usize)?;
        let data_size = cursor.i32()?;
        if data_size < 0 {
            return Err(AupError::InvalidLength);
        }
        let payload = cursor.decompress(data_size as usize)?;
        if timeline.is_none() && payload.starts_with(&EXEDIT_SIGNATURE.to_le_bytes()) {
            timeline = Some(payload);
        }
    }

    read_timeline(&timeline.ok_or(AupError::NoTimeline)?, &mut project)?;
    Ok(project)
}

/// Reads the per-frame arrays that follow the compressed `EditHandle` prefix. Returns the
/// frame count. The arrays themselves are editing state, not timeline data.
fn read_edit_handle_tail(cursor: &mut Cursor<'_>) -> Result<u32, AupError> {
    let frames = cursor.i32()?;
    if frames < 0 || frames as usize > MAX_PROJECT_OBJECTS * 64 {
        return Err(AupError::InvalidLength);
    }
    let frames = frames as usize;
    for _ in 0..4 {
        cursor.decompress(frames * 4)?;
    }
    for _ in 0..6 {
        cursor.decompress(frames)?;
    }
    Ok(frames as u32)
}

/// AviUtl finds the footer by scanning for its own header, and so does this reader: the
/// filter configurations and paste-board images between the per-frame arrays and the footer
/// are editing state this reader never imports, and a project written by another build may
/// carry more of it than the layout above describes.
fn skip_to_footer(cursor: &mut Cursor<'_>) -> Result<(), AupError> {
    while cursor.remaining() >= PROJECT_HEADER.len() {
        if &cursor.data[cursor.offset..cursor.offset + PROJECT_HEADER.len()] == PROJECT_HEADER {
            cursor.offset += PROJECT_HEADER.len();
            return Ok(());
        }
        cursor.offset += 1;
    }
    Err(AupError::Truncated)
}

/// Raw strings read before the code page is known.
#[derive(Default)]
struct RawTimeline {
    layers: Vec<(u32, u32, u32, Vec<u8>)>,
    scenes: Vec<(u32, Vec<u8>, u32, u32, u32)>,
    motion_scripts: Vec<Vec<u8>>,
    effect_types: Vec<(Vec<u8>, u32, u32, u32)>,
    objects: Vec<AupObject>,
}

/// Reads the ExEdit timeline chunk.
fn read_timeline(data: &[u8], project: &mut AupProject) -> Result<(), AupError> {
    let mut cursor = Cursor::new(data);
    if cursor.u32()? != EXEDIT_SIGNATURE {
        return Err(AupError::Unsupported("timeline signature"));
    }
    let effect_type_count = cursor.u32()?;
    let object_count = cursor.u32()?;
    if effect_type_count as usize > 4096 || object_count as usize > MAX_PROJECT_OBJECTS {
        return Err(AupError::TooLarge);
    }
    cursor.offset = 0x2c;
    if cursor.u32()? > 10_000 {
        return Err(AupError::Unsupported("timeline version"));
    }
    let grid_enabled = cursor.u32()? != 0;
    let grid_tempo = cursor.u32()?;
    let grid_offset = cursor.u32()?;
    cursor.offset = 0x5c;
    let grid_beat = cursor.u32()?;
    project.bpm_grid = grid_enabled.then_some(BpmGrid {
        tempo: grid_tempo,
        offset: grid_offset,
        beat: grid_beat,
    });
    cursor.offset = 0x64;
    project.editing_scene = cursor.u32()?;
    let scene_count = cursor.u32()?;
    let layer_count = cursor.u32()?;
    let scene_size = cursor.u32()?;
    let layer_size = cursor.u32()?;
    if scene_size as usize != SCENE_SIZE || layer_size as usize != LAYER_SIZE {
        return Err(AupError::Unsupported("scene or layer record size"));
    }
    cursor.offset = 0x78;
    cursor.skip(4)?; // unknown field 0x78
    let script_count = cursor.u32()?;
    if scene_count as usize > 4096 || layer_count as usize > 4096 || script_count as usize > 4096 {
        return Err(AupError::TooLarge);
    }
    cursor.offset = 0x100;

    let mut raw = RawTimeline::default();
    for _ in 0..layer_count {
        let record = cursor.take(LAYER_SIZE)?;
        raw.layers.push((
            u32::from_le_bytes(record[0..4].try_into().expect("four bytes")),
            u32::from_le_bytes(record[4..8].try_into().expect("four bytes")),
            u32::from_le_bytes(record[8..12].try_into().expect("four bytes")),
            record[12..76].to_vec(),
        ));
    }
    for _ in 0..scene_count {
        let record = cursor.take(SCENE_SIZE)?;
        let index = u32::from_le_bytes(record[0..4].try_into().expect("four bytes"));
        let width = u32::from_le_bytes(record[0x48..0x4c].try_into().expect("four bytes"));
        let height = u32::from_le_bytes(record[0x4c..0x50].try_into().expect("four bytes"));
        let length = u32::from_le_bytes(record[0x50..0x54].try_into().expect("four bytes"));
        if width > i32::MAX as u32 || height > i32::MAX as u32 || length > i32::MAX as u32 {
            return Err(AupError::TooLarge);
        }
        raw.scenes
            .push((index, record[8..72].to_vec(), width, height, length));
    }
    for _ in 0..script_count {
        let record = cursor.take(SCRIPT_SIZE)?;
        raw.motion_scripts.push(record.to_vec());
    }
    for _ in 0..effect_type_count {
        let record = cursor.take(EFFECT_TYPE_SIZE)?;
        let trackbars = u32::from_le_bytes(record[4..8].try_into().expect("four bytes"));
        let checkboxes = u32::from_le_bytes(record[8..12].try_into().expect("four bytes"));
        let ext_size = u32::from_le_bytes(record[12..16].try_into().expect("four bytes"));
        if trackbars > 64 || checkboxes > 48 || ext_size > 1 << 20 {
            return Err(AupError::Unsupported("effect type counts"));
        }
        raw.effect_types
            .push((record[16..].to_vec(), trackbars, checkboxes, ext_size));
    }

    let mut last_chain_group = u32::MAX;
    // A midpoint continuation stores no extended data, and ExEdit takes both the effect's
    // enabled state and its payload from the first object of the chain.
    let mut chain_head: Option<Vec<AupFilter>> = None;
    for _ in 0..object_count {
        let (mut object, chain_group) = read_object(&mut cursor, &raw, last_chain_group)?;
        if object.chain {
            if let Some(head) = &chain_head {
                for (filter, head_filter) in object.filters.iter_mut().zip(head) {
                    filter.enabled = head_filter.enabled;
                    // A drawing's extended data is a four-byte blend mode, not a payload;
                    // copying it would add a parameter the continuation never had. The
                    // object-type payloads (text, figure, media, script, edge colour) are
                    // larger and are what a continuation must inherit.
                    let payload_effect = head_filter.ext.len() > 4;
                    // Extended data is the object-type payload (text body, script name,
                    // figure, media path). A drawing effect's blend mode is not copied:
                    // the reference export leaves a continuation's drawing at its default.
                    if payload_effect && filter.ext.is_empty() {
                        // Reference-counted storage makes inheritance a pointer
                        // clone instead of a second full copy of the payload.
                        filter.ext = head_filter.ext.clone();
                    }
                }
            }
        } else {
            chain_head = Some(object.filters.clone());
        }
        last_chain_group = chain_group;
        raw.objects.push(object);
    }

    let encoding = detect_encoding(&raw);
    project.encoding = encoding;
    project.scenes = raw
        .scenes
        .into_iter()
        .map(|(index, name, width, height, length)| AupScene {
            index,
            name: encoding.decode(c_string(&name)),
            width,
            height,
            length,
        })
        .collect();
    project.layers = raw
        .layers
        .into_iter()
        .map(|(scene, index, flags, name)| AupLayer {
            index,
            scene,
            name: encoding.decode(c_string(&name)),
            hidden: flags & 1 != 0,
            locked: flags & 2 != 0,
        })
        .collect();
    project.motion_scripts = raw
        .motion_scripts
        .iter()
        .map(|name| encoding.decode(c_string(name)))
        .collect();
    project.effect_types = raw
        .effect_types
        .into_iter()
        .map(|(name, trackbars, checkboxes, ext_size)| AupEffectType {
            name: encoding.decode(c_string(&name)),
            trackbars,
            checkboxes,
            ext_size,
        })
        .collect();
    project.objects = raw.objects;
    let mut scene_indices = HashSet::new();
    for scene in &project.scenes {
        if !scene_indices.insert(scene.index) {
            return Err(AupError::Unsupported("duplicate scene index"));
        }
    }
    Ok(())
}

/// Picks the code page from the strings the project itself carries. AviUtl writes text in the
/// operating system's ANSI code page, so a stock install produces Shift JIS and a Chinese
/// translation pack produces GBK; the same detector the object-file reader uses breaks the
/// tie when both decode cleanly.
fn detect_encoding(raw: &RawTimeline) -> TextEncoding {
    let mut sample = Vec::new();
    for (_, name, ..) in &raw.scenes {
        sample.extend_from_slice(name);
    }
    for (.., name) in &raw.layers {
        sample.extend_from_slice(name);
    }
    for name in &raw.motion_scripts {
        sample.extend_from_slice(name);
    }
    for (name, ..) in &raw.effect_types {
        sample.extend_from_slice(name);
    }
    if sample.iter().all(u8::is_ascii) {
        return TextEncoding::ShiftJis;
    }
    TextEncoding::detect(&sample)
}

/// Reads one object record, including its extended data.
fn read_object(
    cursor: &mut Cursor<'_>,
    raw: &RawTimeline,
    last_chain_group: u32,
) -> Result<(AupObject, u32), AupError> {
    let record = cursor.take(OBJECT_SIZE)?;
    let field_u32 = |offset: usize| {
        u32::from_le_bytes(record[offset..offset + 4].try_into().expect("four bytes"))
    };
    let ext_size = field_u32(0xf4) as usize;
    let ext: Arc<[u8]> = Arc::from(cursor.take(ext_size)?);
    let chain_group = field_u32(OBJECT_CHAIN_GROUP);
    let mut object = AupObject {
        start: field_u32(8),
        end: field_u32(12),
        layer: field_u32(0x5c0),
        scene: field_u32(0x5c4),
        flags: field_u32(0),
        group: field_u32(0x4bc),
        chain_group,
        chain: chain_group != u32::MAX && chain_group == last_chain_group && ext_size == 0,
        ..AupObject::default()
    };
    let mut trackbar_index = 0usize;
    let mut checkbox_index = 0usize;
    let mut ext_offset = 0usize;
    for effect in 0..12 {
        let start = 0x54 + effect * 12;
        let type_index =
            i32::from_le_bytes(record[start..start + 4].try_into().expect("four bytes"));
        if type_index < 0 {
            break;
        }
        let Some((_, trackbars, checkboxes, effect_ext_size)) =
            raw.effect_types.get(type_index as usize)
        else {
            return Err(AupError::Corrupt);
        };
        let offset = i32::from_le_bytes(
            record[start + 8..start + 12]
                .try_into()
                .expect("four bytes"),
        );
        let mut filter = AupFilter {
            type_index: type_index as usize,
            enabled: record[0xe4 + effect] & 1 != 0,
            ..AupFilter::default()
        };
        if trackbar_index + *trackbars as usize > 64 || checkbox_index + *checkboxes as usize > 48 {
            return Err(AupError::Corrupt);
        }
        for _ in 0..*trackbars {
            let base = trackbar_index * 4;
            filter.trackbars.push(AupTrackbar {
                current: i32::from_le_bytes(
                    record[0xf8 + base..0xf8 + base + 4]
                        .try_into()
                        .expect("four bytes"),
                ),
                next: i32::from_le_bytes(
                    record[0x1f8 + base..0x1f8 + base + 4]
                        .try_into()
                        .expect("four bytes"),
                ),
                transition: u32::from_le_bytes(
                    record[0x2f8 + base..0x2f8 + base + 4]
                        .try_into()
                        .expect("four bytes"),
                ),
                parameter: i32::from_le_bytes(
                    record[0x4c0 + base..0x4c0 + base + 4]
                        .try_into()
                        .expect("four bytes"),
                ),
            });
            trackbar_index += 1;
        }
        for _ in 0..*checkboxes {
            let base = checkbox_index * 4;
            filter.checkboxes.push(i32::from_le_bytes(
                record[0x3f8 + base..0x3f8 + base + 4]
                    .try_into()
                    .expect("four bytes"),
            ));
            checkbox_index += 1;
        }
        if !object.chain {
            if offset < 0 {
                return Err(AupError::Corrupt);
            }
            let start_ext = offset as usize;
            let end_ext = start_ext
                .checked_add(*effect_ext_size as usize)
                .filter(|end| *end <= ext.len())
                .ok_or(AupError::Corrupt)?;
            // Every effect in this object shares one allocation of the
            // extension blob and keeps only its byte range. A repeated range
            // cannot multiply memory twelvefold, while legitimate projects
            // with more than 16 MiB of text/script payloads still parse.
            filter.ext = AupExtension::from_shared(Arc::clone(&ext), start_ext, end_ext);
            ext_offset = ext_offset.max(end_ext);
        }
        object.filters.push(filter);
    }
    if ext_offset > ext_size {
        return Err(AupError::Corrupt);
    }
    let converted_limit = i32::MAX as u32 - 1;
    if object.start > converted_limit
        || object.end > converted_limit
        || object.layer > converted_limit
        || (object.group != 0 && object.group > i32::MAX as u32)
    {
        return Err(AupError::TooLarge);
    }
    Ok((object, chain_group))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mirrors AviUtl's own compressor so a synthetic project round-trips.
    fn compress(data: &[u8]) -> Vec<u8> {
        let mut output = Vec::new();
        let mut index = 0;
        while index < data.len() {
            let run = data[index..]
                .iter()
                .take_while(|byte| **byte == data[index])
                .count();
            if run >= 4 {
                let length = run.min(0x7f_ffff);
                if length < 0x80 {
                    output.push((length as u8) | 0x80);
                } else {
                    output.extend_from_slice(&(((length as u32) << 8) | 0x80).to_le_bytes()[..4]);
                }
                output.push(data[index]);
                index += length;
                continue;
            }
            let start = index;
            while index < data.len() {
                let run = data[index..]
                    .iter()
                    .take_while(|byte| **byte == data[index])
                    .count();
                if run >= 4 && index - start > 0 {
                    break;
                }
                index += 1;
            }
            let length = index - start;
            if length < 0x80 {
                output.push(length as u8);
            } else {
                output.extend_from_slice(&((length as u32) << 8).to_le_bytes()[..4]);
            }
            output.extend_from_slice(&data[start..index]);
        }
        output
    }

    /// Builds a minimal but structurally complete project.
    struct Builder {
        objects: Vec<Vec<u8>>,
        effect_types: Vec<(u32, u32, u32, u32, Vec<u8>)>,
        layers: Vec<[u8; LAYER_SIZE]>,
        scenes: Vec<[u8; SCENE_SIZE]>,
        editing_scene: u32,
        grid: Option<(u32, u32, u32)>,
    }

    impl Builder {
        fn new() -> Self {
            Self {
                objects: Vec::new(),
                effect_types: Vec::new(),
                layers: Vec::new(),
                scenes: Vec::new(),
                editing_scene: 0,
                grid: None,
            }
        }

        fn effect_type(&mut self, trackbars: u32, checkboxes: u32, ext: u32, name: &str) -> usize {
            let mut bytes = vec![0u8; 96];
            bytes[..name.len()].copy_from_slice(name.as_bytes());
            self.effect_types
                .push((1, trackbars, checkboxes, ext, bytes));
            self.effect_types.len() - 1
        }

        fn scene(&mut self, index: u32, width: u32, height: u32, length: u32) -> &mut Self {
            let mut record = [0u8; SCENE_SIZE];
            record[0..4].copy_from_slice(&index.to_le_bytes());
            record[0x48..0x4c].copy_from_slice(&width.to_le_bytes());
            record[0x4c..0x50].copy_from_slice(&height.to_le_bytes());
            record[0x50..0x54].copy_from_slice(&length.to_le_bytes());
            self.scenes.push(record);
            self
        }

        fn layer(&mut self, scene: u32, index: u32, flags: u32, name: &str) -> &mut Self {
            let mut record = [0u8; LAYER_SIZE];
            record[0..4].copy_from_slice(&scene.to_le_bytes());
            record[4..8].copy_from_slice(&index.to_le_bytes());
            record[8..12].copy_from_slice(&flags.to_le_bytes());
            record[12..12 + name.len()].copy_from_slice(name.as_bytes());
            self.layers.push(record);
            self
        }

        fn object(&mut self, record: Vec<u8>) -> &mut Self {
            self.objects.push(record);
            self
        }

        fn timeline(&self) -> Vec<u8> {
            let mut data = Vec::new();
            data.extend_from_slice(&EXEDIT_SIGNATURE.to_le_bytes());
            data.extend_from_slice(&(self.effect_types.len() as u32).to_le_bytes());
            data.extend_from_slice(&(self.objects.len() as u32).to_le_bytes());
            data.resize(0x64, 0);
            if let Some((tempo, offset, beat)) = self.grid {
                data[0x30..0x34].copy_from_slice(&1u32.to_le_bytes());
                data[0x34..0x38].copy_from_slice(&tempo.to_le_bytes());
                data[0x38..0x3c].copy_from_slice(&offset.to_le_bytes());
                data[0x5c..0x60].copy_from_slice(&beat.to_le_bytes());
            }
            data.extend_from_slice(&self.editing_scene.to_le_bytes());
            data.extend_from_slice(&(self.scenes.len() as u32).to_le_bytes());
            data.extend_from_slice(&(self.layers.len() as u32).to_le_bytes());
            data.extend_from_slice(&(SCENE_SIZE as u32).to_le_bytes());
            data.extend_from_slice(&(LAYER_SIZE as u32).to_le_bytes());
            data.resize(0x100, 0);
            for layer in &self.layers {
                data.extend_from_slice(layer);
            }
            for scene in &self.scenes {
                data.extend_from_slice(scene);
            }
            for (flag, trackbars, checkboxes, ext, name) in &self.effect_types {
                data.extend_from_slice(&flag.to_le_bytes());
                data.extend_from_slice(&trackbars.to_le_bytes());
                data.extend_from_slice(&checkboxes.to_le_bytes());
                data.extend_from_slice(&ext.to_le_bytes());
                data.extend_from_slice(name);
            }
            for object in &self.objects {
                data.extend_from_slice(object);
            }
            data
        }

        fn file(&self) -> Vec<u8> {
            let timeline = self.timeline();
            let mut file = Vec::new();
            file.extend_from_slice(PROJECT_HEADER);
            file.extend_from_slice(&(EDIT_HANDLE_SIZE as i32).to_le_bytes());
            file.extend_from_slice(&1u32.to_le_bytes());
            file.resize(file.len() + 520, 0);
            let mut handle = vec![0u8; EDIT_HANDLE_SIZE - EDIT_HANDLE_PREFIX];
            let mut put = |offset: usize, value: i32| {
                handle[offset - EDIT_HANDLE_PREFIX..offset - EDIT_HANDLE_PREFIX + 4]
                    .copy_from_slice(&value.to_le_bytes());
            };
            put(0x310, 1280);
            put(0x314, 720);
            put(0x468, 1);
            put(0x46c, 30);
            put(0x3fc, 44100);
            file.extend_from_slice(&compress(&handle));
            file.extend_from_slice(&120i32.to_le_bytes());
            for _ in 0..4 {
                file.extend_from_slice(&compress(&vec![0u8; 120 * 4]));
            }
            for _ in 0..6 {
                file.extend_from_slice(&compress(&[0u8; 120]));
            }
            file.extend_from_slice(PROJECT_HEADER);
            file.extend_from_slice(FILTER_HEADER);
            file.extend_from_slice(&13i32.to_le_bytes());
            file.extend_from_slice(b"extended edit");
            file.extend_from_slice(&(timeline.len() as i32).to_le_bytes());
            file.extend_from_slice(&compress(&timeline));
            file
        }
    }

    fn object_record(effects: &[(usize, i32)], ext: &[u8]) -> Vec<u8> {
        let mut record = vec![0u8; OBJECT_SIZE + ext.len()];
        record[0..4].copy_from_slice(&1u32.to_le_bytes());
        record[8..12].copy_from_slice(&9u32.to_le_bytes());
        record[12..16].copy_from_slice(&29u32.to_le_bytes());
        record[0x50..0x54].copy_from_slice(&u32::MAX.to_le_bytes());
        record[0xf4..0xf8].copy_from_slice(&(ext.len() as u32).to_le_bytes());
        for slot in 0..12 {
            record[0x54 + slot * 12..0x54 + slot * 12 + 4].copy_from_slice(&(-1i32).to_le_bytes());
        }
        for (index, (effect_type, ext_offset)) in effects.iter().enumerate() {
            let base = 0x54 + index * 12;
            record[base..base + 4].copy_from_slice(&(*effect_type as i32).to_le_bytes());
            record[base + 8..base + 12].copy_from_slice(&ext_offset.to_le_bytes());
            record[0xe4 + index] = 1;
        }
        record[OBJECT_SIZE..].copy_from_slice(ext);
        record
    }

    #[test]
    fn decompress_reads_literal_and_repeat_runs() {
        let data = [3u8, 1, 2, 3, 0x83, 7, 2, 9, 8];
        let mut output = [0u8; 8];
        Cursor::new(&data)
            .decompress_into(&mut output)
            .expect("decompress");
        assert_eq!(output, [1, 2, 3, 7, 7, 7, 9, 8]);
    }

    #[test]
    fn a_zero_length_run_is_rejected() {
        // A literal run of length zero would never advance the output cursor.
        let data = [0u8, 0, 0, 0];
        let mut output = [0u8; 4];
        assert!(matches!(
            Cursor::new(&data).decompress_into(&mut output),
            Err(AupError::Corrupt)
        ));
    }

    #[test]
    fn compress_round_trips_through_decompress() {
        let mut data = vec![0u8; 4096];
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        data.extend_from_slice(&[9; 300]);
        let compressed = compress(&data);
        let mut output = vec![0u8; data.len()];
        Cursor::new(&compressed)
            .decompress_into(&mut output)
            .expect("decompress");
        assert_eq!(output, data);
    }

    #[test]
    fn rejects_data_that_is_not_a_project() {
        assert!(matches!(parse(b"hello"), Err(AupError::NotAProject)));
    }

    #[test]
    fn reads_a_synthetic_project() {
        let mut builder = Builder::new();
        builder.scene(0, 1280, 720, 120);
        builder.scene(1, 400, 600, 60);
        let figure = builder.effect_type(3, 2, 264, "図形");
        let draw = builder.effect_type(6, 1, 4, "標準描画");
        let mut ext = vec![0u8; 264 + 4];
        ext[0..4].copy_from_slice(&2u32.to_le_bytes());
        ext[4..8].copy_from_slice(&[0xff, 0x00, 0x00, 0x00]);
        let mut record = object_record(&[(figure, 0), (draw, 264)], &ext);
        record[0x5c0..0x5c4].copy_from_slice(&2u32.to_le_bytes());
        builder.object(record);
        let file = builder.file();

        let project = parse(&file).expect("parse");
        assert_eq!(project.width, 1280);
        assert_eq!(project.fps(), 30.0);
        assert_eq!(project.scenes.len(), 2);
        assert_eq!(project.scenes[1].width, 400);
        assert_eq!(project.objects.len(), 1);
        assert_eq!(project.objects[0].start, 9);
        assert_eq!(project.objects[0].filters.len(), 2);

        let exo = project.to_exo_file(0).expect("convert scene");
        assert_eq!(exo.header.width, 1280);
        assert_eq!(exo.header.length, 120);
        assert_eq!(exo.objects.len(), 1);
        let figure = &exo.objects[0].filters[0];
        assert_eq!(figure.display_name(), "図形");
        assert_eq!(figure.value("type"), Some("2"));
        assert_eq!(figure.value("color"), Some("ff0000"));
        assert_eq!(exo.objects[0].start, 10);
        assert_eq!(exo.objects[0].layer, 3);
    }

    #[test]
    fn a_scene_uses_its_own_size_and_objects() {
        let mut builder = Builder::new();
        builder.scene(0, 1280, 720, 120);
        builder.scene(1, 400, 600, 60);
        let figure = builder.effect_type(3, 2, 0, "図形");
        let mut record = object_record(&[(figure, 0)], &[]);
        record[0x5c4..0x5c8].copy_from_slice(&1u32.to_le_bytes());
        builder.object(record);
        let project = parse(&builder.file()).expect("parse");
        let exo = project.to_exo_file(1).expect("convert scene");
        assert_eq!(exo.header.width, 400);
        assert_eq!(exo.header.height, 600);
        assert_eq!(exo.header.length, 60);
        assert_eq!(exo.objects.len(), 1);
        assert!(
            project
                .to_exo_file(0)
                .expect("convert scene")
                .objects
                .is_empty()
        );
    }

    #[test]
    fn clipping_and_overlay_are_separate_object_flags() {
        let mut builder = Builder::new();
        builder.scene(0, 1280, 720, 120);
        let text = builder.effect_type(2, 5, 2096, "テキスト");
        let mut record = object_record(&[(text, 0)], &vec![0u8; 2096]);
        record[0..4].copy_from_slice(&(1u32 | 0x100 | 0x40000).to_le_bytes());
        builder.object(record);
        let project = parse(&builder.file()).expect("parse");
        assert!(project.objects[0].clipping());
        assert!(project.objects[0].media_filter());
        let exo = project.to_exo_file(0).expect("convert scene");
        assert!(exo.objects[0].clipping);
        // ExEdit writes overlay=1 for a media-filter object whether or not it clips.
        assert!(exo.objects[0].overlay);
    }

    #[test]
    fn reads_text_payload_and_script_names() {
        let mut builder = Builder::new();
        builder.scene(0, 640, 480, 30);
        let text = builder.effect_type(2, 5, 2096, "テキスト");
        let script = builder.effect_type(4, 2, 516, "カスタムオブジェクト");
        let mut ext = vec![0u8; 2096 + 516];
        ext[2] = 1;
        ext[5] = 0xfc; // -4 as the byte ExEdit stores
        ext[6] = 0x9c; // -100
        ext[8..12].copy_from_slice(&[0xff, 0x80, 0x00, 0x00]);
        ext[0x10..0x10 + 9].copy_from_slice(b"MS Gothic");
        ext[0x30..0x34].copy_from_slice(&[b'H', 0, b'i', 0]);
        let script_start = 2096;
        ext[script_start..script_start + 2].copy_from_slice(&4i16.to_le_bytes());
        ext[script_start + 2..script_start + 4].copy_from_slice(&1i16.to_le_bytes());
        ext[script_start + 4..script_start + 4 + "千鳥格子".len()]
            .copy_from_slice("千鳥格子".as_bytes());
        ext[script_start + 260..script_start + 260 + 5].copy_from_slice(b"col=1");
        let record = object_record(&[(text, 0), (script, 2096)], &ext);
        builder.object(record);
        let project = parse(&builder.file()).expect("parse");
        let exo = project.to_exo_file(0).expect("convert scene");
        let text = &exo.objects[0].filters[0];
        assert_eq!(text.value("soft"), Some("1"));
        assert_eq!(text.value("spacing_x"), Some("252"));
        assert_eq!(text.value("spacing_y"), Some("156"));
        assert_eq!(text.value("color"), Some("ff8000"));
        assert_eq!(text.value("font"), Some("MS Gothic"));
        assert_eq!(text.utf16_text("text").as_deref(), Some("Hi"));
        let script = &exo.objects[0].filters[1];
        assert_eq!(script.value("name"), Some("千鳥格子"));
        assert_eq!(script.value("param"), Some("col=1"));
        assert_eq!(script.value("type"), Some("4"));
        assert_eq!(script.value("filter"), Some("1"));
    }

    #[test]
    fn unknown_effects_keep_their_name_and_extended_data() {
        let mut builder = Builder::new();
        builder.scene(0, 640, 480, 30);
        let effect = builder.effect_type(0, 0, 0, "プラグイン効果");
        let record = object_record(&[(effect, 0)], &[]);
        builder.object(record);
        let project = parse(&builder.file()).expect("parse");
        let exo = project.to_exo_file(0).expect("convert scene");
        assert_eq!(exo.objects[0].filters[0].display_name(), "プラグイン効果");
    }

    #[test]
    fn the_bpm_grid_is_read_only_when_enabled() {
        let mut builder = Builder::new();
        builder.scene(0, 640, 480, 30);
        let project = parse(&builder.file()).expect("parse");
        assert!(project.bpm_grid.is_none());

        let mut builder = Builder::new();
        builder.scene(0, 640, 480, 30);
        builder.grid = Some((12_800_000, 15, 4));
        let project = parse(&builder.file()).expect("parse");
        assert_eq!(
            project.bpm_grid,
            Some(BpmGrid {
                tempo: 12_800_000,
                offset: 15,
                beat: 4,
            })
        );
    }

    #[test]
    fn a_project_without_a_scene_table_keeps_its_objects() {
        let mut builder = Builder::new();
        let figure = builder.effect_type(3, 2, 0, "図形");
        let record = object_record(&[(figure, 0)], &[]);
        builder.object(record);
        let project = parse(&builder.file()).expect("parse");
        assert!(project.scenes.is_empty());
        let exo = project.to_exo_file(0).expect("convert scene");
        assert_eq!(exo.objects.len(), 1);
        assert_eq!(exo.header.width, 1280);
    }

    #[test]
    fn a_button_slot_is_not_written_as_a_parameter() {
        // 動画ファイル owns three checkbox slots, but the third is the 参照ファイル button.
        let mut builder = Builder::new();
        builder.scene(0, 640, 480, 30);
        let video = builder.effect_type(2, 3, 284, "動画ファイル");
        let mut record = object_record(&[(video, 0)], &vec![0u8; 284]);
        record[0x3f8..0x3fc].copy_from_slice(&1i32.to_le_bytes());
        record[0x3fc..0x400].copy_from_slice(&0i32.to_le_bytes());
        record[0x400..0x404].copy_from_slice(&0i32.to_le_bytes());
        builder.object(record);
        let project = parse(&builder.file()).expect("parse");
        let exo = project.to_exo_file(0).expect("convert scene");
        let filter = &exo.objects[0].filters[0];
        assert_eq!(filter.value("ループ再生"), Some("1"));
        assert_eq!(filter.value("参照ファイル"), None);
    }

    #[test]
    fn a_chained_object_takes_its_effect_state_from_the_first_section() {
        let mut builder = Builder::new();
        builder.scene(0, 640, 480, 30);
        let figure = builder.effect_type(3, 2, 264, "図形");
        let mut first = object_record(&[(figure, 0)], &vec![0u8; 264]);
        first[0x50..0x54].copy_from_slice(&0u32.to_le_bytes());
        first[0xe4] = 0; // disabled on the first section
        let mut second = object_record(&[(figure, 0)], &[]);
        second[0x50..0x54].copy_from_slice(&0u32.to_le_bytes());
        second[0xe4] = 1; // the continuation's own byte says enabled
        builder.object(first).object(second);
        let project = parse(&builder.file()).expect("parse");
        assert!(project.objects[1].chain);
        assert!(!project.objects[1].filters[0].enabled);
    }

    #[test]
    fn layer_names_and_flags_are_kept() {
        let mut builder = Builder::new();
        builder.scene(0, 640, 480, 30);
        builder.layer(0, 2, 1, "字幕");
        builder.layer(0, 3, 2, "BGM");
        let project = parse(&builder.file()).expect("parse");
        assert_eq!(project.layers.len(), 2);
        assert_eq!(project.layers[0].index, 2);
        assert_eq!(project.layers[0].name, "字幕");
        assert!(project.layers[0].hidden);
        assert!(project.layers[1].locked);
    }

    #[test]
    fn chained_objects_follow_their_group() {
        let mut builder = Builder::new();
        builder.scene(0, 640, 480, 30);
        let figure = builder.effect_type(3, 2, 264, "図形");
        let mut first = object_record(&[(figure, 0)], &vec![0u8; 264]);
        first[0x50..0x54].copy_from_slice(&7u32.to_le_bytes());
        let mut second = object_record(&[(figure, 0)], &[]);
        second[0x50..0x54].copy_from_slice(&7u32.to_le_bytes());
        builder.object(first).object(second);
        let project = parse(&builder.file()).expect("parse");
        assert!(!project.objects[0].chain);
        assert!(project.objects[1].chain);
    }

    #[test]
    fn large_extension_payloads_share_storage_without_a_16_mib_project_cap() {
        let mut builder = Builder::new();
        builder.scene(0, 640, 480, 30);
        let unknown = builder.effect_type(0, 0, 1 << 20, "不明");
        // Two effects referencing the same range share one allocation, while a
        // project with more than 16 MiB of distinct payloads still parses.
        builder.object(object_record(
            &[(unknown, 0), (unknown, 0)],
            &vec![1u8; 1 << 20],
        ));
        for _ in 0..16 {
            builder.object(object_record(&[(unknown, 0)], &vec![0u8; 1 << 20]));
        }
        let project = parse(&builder.file()).expect("large project with valid payloads parses");
        assert_eq!(project.objects.len(), 17);
        let first = &project.objects[0];
        assert!(Arc::ptr_eq(
            &first.filters[0].ext.blob,
            &first.filters[1].ext.blob
        ));
        assert_eq!(first.filters[0].ext.len(), 1 << 20);
        assert_eq!(project.objects[16].filters[0].ext.len(), 1 << 20);
    }

    #[test]
    fn inherited_unknown_payloads_are_bounded_during_conversion() {
        let mut builder = Builder::new();
        builder.scene(0, 640, 480, 30);
        let unknown = builder.effect_type(0, 0, 1 << 20, "不明");
        let mut head = object_record(&[(unknown, 0)], &vec![1u8; 1 << 20]);
        head[0x50..0x54].copy_from_slice(&7u32.to_le_bytes());
        builder.object(head);
        for _ in 0..64 {
            let mut continuation = object_record(&[(unknown, 0)], &[]);
            continuation[0x50..0x54].copy_from_slice(&7u32.to_le_bytes());
            builder.object(continuation);
        }
        let project = parse(&builder.file()).expect("shared payloads parse");
        assert!(
            project
                .objects
                .iter()
                .all(|object| { object.filters[0].ext.len() == 1 << 20 })
        );
        assert!(matches!(project.to_exo_file(0), Err(AupError::TooLarge)));
    }

    #[test]
    fn scene_conversions_share_one_materialization_budget() {
        let mut builder = Builder::new();
        builder.scene(0, 640, 480, 30);
        builder.scene(1, 640, 480, 30);
        let unknown = builder.effect_type(0, 0, 1 << 20, "不明");
        for scene in [0u32, 1] {
            let mut head = object_record(&[(unknown, 0)], &vec![1u8; 1 << 20]);
            head[0x50..0x54].copy_from_slice(&7u32.to_le_bytes());
            head[0x5c4..0x5c8].copy_from_slice(&scene.to_le_bytes());
            builder.object(head);
            let mut continuation = object_record(&[(unknown, 0)], &[]);
            continuation[0x50..0x54].copy_from_slice(&7u32.to_le_bytes());
            continuation[0x5c4..0x5c8].copy_from_slice(&scene.to_le_bytes());
            builder.object(continuation);
        }
        let project = parse(&builder.file()).expect("shared payloads parse");
        // Each scene needs 4 MiB of hex materialization if measured alone.
        let mut budget = 5 << 20;
        project
            .to_exo_file_with_budget(0, &mut budget)
            .expect("first scene fits");
        assert!(matches!(
            project.to_exo_file_with_budget(1, &mut budget),
            Err(AupError::TooLarge)
        ));
    }

    #[test]
    fn decoded_text_extensions_charge_their_utf8_expansion() {
        let mut builder = Builder::new();
        builder.scene(0, 640, 480, 30);
        let figure = builder.effect_type(3, 2, 264, "図形");
        builder.object(object_record(&[(figure, 0)], &vec![0xa6; 264]));
        let project = parse(&builder.file()).expect("figure payload parses");
        let mut budget = 528;
        assert!(matches!(
            project.to_exo_file_with_budget(0, &mut budget),
            Err(AupError::TooLarge)
        ));

        let mut hex_builder = Builder::new();
        hex_builder.scene(0, 640, 480, 30);
        let unknown = hex_builder.effect_type(0, 0, 264, "不明");
        hex_builder.object(object_record(&[(unknown, 0)], &vec![1u8; 264]));
        let hex_project = parse(&hex_builder.file()).expect("hex payload parses");
        let mut budget = 528;
        hex_project
            .to_exo_file_with_budget(0, &mut budget)
            .expect("hex payload still uses the two-byte charge");
        assert_eq!(budget, 0);
    }
}
