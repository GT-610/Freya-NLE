//! AviUtl2 project files (`.aup2`).
//!
//! AviUtl2 replaced the binary project container with a text document: UTF-8 (no BOM),
//! CRLF, one `[section]` per scene, object, or effect, and `key=value` lines inside. The
//! document is laid out as
//!
//! ```text
//! [project]          version, current scene, project path
//! [scene.N]          frame size, rate, audio rate, tempo grid
//! [ObjectID]         layer, frame range, selection
//! [ObjectID.EffectID] effect.name plus that effect's items
//! ```
//!
//! This reader keeps every section and value, including ones it does not model, because
//! AviUtl2 and third-party effects add items freely. The format notes this layout comes
//! from are part of `aviutl2-api` (MIT): `docs/aup2_format_specification.md` and the
//! projects the library ships as fixtures.
//!
//! Values keep their file form. A static value is a decimal, an animated value is
//! `start,end,motion,parameter`, a colour is six hex digits that must not be read as a
//! number, and text uses `\\n` and `\\\\` escapes. The accessors below expose the number
//! forms; the caller decides which items mean what.

use std::collections::{HashMap, HashSet};

/// The largest project this reader accepts.
pub const MAX_AUP2_BYTES: usize = 256 << 20;
/// The largest number of sections (scenes, objects and effects) one project may carry.
pub const MAX_AUP2_SECTIONS: usize = 200_000;
/// The largest single line, which bounds one key or value.
pub const MAX_AUP2_LINE_BYTES: usize = 1 << 20;
/// Upper bound on key/value entries carried by one section.
pub const MAX_AUP2_ENTRIES_PER_SECTION: usize = 4096;
/// Upper bound on entries across the whole project. A long project with many
/// thousands of objects/effects can carry hundreds of thousands of keys, while
/// a million entries still bound the parser's worst-case allocation.
pub const MAX_AUP2_TOTAL_ENTRIES: usize = 1_000_000;
/// The largest number of effects attached to one object.
pub const MAX_AUP2_EFFECTS: usize = 4096;

/// Why an `.aup2` file could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Aup2Error {
    /// The file is larger than [`MAX_AUP2_BYTES`].
    TooLarge,
    /// The file is not valid UTF-8.
    NotUtf8,
    /// The file has more sections than the reader allows.
    TooManySections,
    /// A line is longer than the reader allows or a number does not parse.
    Syntax {
        /// 1-based line number.
        line: usize,
        complaint: &'static str,
    },
}

impl std::fmt::Display for Aup2Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => write!(formatter, "the AviUtl2 project is too large"),
            Self::NotUtf8 => write!(
                formatter,
                "the AviUtl2 project is not UTF-8 (unlike ExEdit object files, `.aup2` is UTF-8)"
            ),
            Self::TooManySections => write!(
                formatter,
                "the AviUtl2 project has more sections than are supported"
            ),
            Self::Syntax { line, complaint } => {
                write!(formatter, "AviUtl2 project line {line}: {complaint}")
            }
        }
    }
}

impl std::error::Error for Aup2Error {}

/// One `key=value` pair, in file order.
pub type Entry = (String, String);

/// One effect section, `[ObjectID.EffectID]`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Aup2Effect {
    /// The effect's own id, the number after the dot.
    pub id: u32,
    /// `effect.name`. Empty when the file omitted it.
    pub name: String,
    /// Every other item, in file order.
    pub entries: Vec<Entry>,
    /// `effect.disable` is `1`.
    pub disabled: bool,
}

impl Aup2Effect {
    /// Any value by key.
    pub fn value(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    /// An item's text with the documented `\\n` and `\\\\` escapes resolved.
    pub fn text(&self, key: &str) -> Option<String> {
        self.value(key).map(unescape)
    }
}

/// One timeline object, `[ObjectID]`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Aup2Object {
    /// The object id, the number in the section header.
    pub id: u32,
    /// 0-based layer; higher layers draw above lower ones.
    pub layer: i32,
    /// 0-based first frame.
    pub start: i32,
    /// 0-based last frame, inclusive.
    pub end: i32,
    /// The object was selected when the project was saved.
    pub focus: bool,
    /// Section boundaries inside the object, in frames. AviUtl2 writes
    /// `frame=start[,section…],end`; this reader keeps the object as one clip and records the
    /// boundaries instead of modelling per-section values.
    pub sections: Vec<i32>,
    /// The object's `layer`, `frame` and `focus` lines and anything else it carried.
    pub entries: Vec<Entry>,
    /// Effects in file (evaluation) order.
    pub effects: Vec<Aup2Effect>,
}

impl Aup2Object {
    /// Number of frames the object occupies.
    pub fn duration(&self) -> i32 {
        self.end.saturating_sub(self.start).saturating_add(1).max(0)
    }

    /// The first effect, which the format defines as the input effect (text, figure,
    /// image, video, audio, or a script).
    pub fn input_effect(&self) -> Option<&Aup2Effect> {
        self.effects.first()
    }

    /// The effect called `name`.
    pub fn effect(&self, name: &str) -> Option<&Aup2Effect> {
        self.effects.iter().find(|effect| effect.name == name)
    }

    /// Any object-level value by key. AviUtl2 writes routing flags such as `camera`,
    /// `clipping`, `clipping.upper` and `group.control` beside `layer` and `frame`; the
    /// reader keeps them without deciding what they mean.
    pub fn value(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    /// Whether an object-level flag is set to a nonzero value.
    pub fn flag(&self, key: &str) -> bool {
        self.value(key).is_some_and(|value| {
            let value = value.trim();
            value != "0" && value != "0.00"
        })
    }
}

/// One scene, `[scene.N]`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Aup2Scene {
    /// N in `[scene.N]`, 0-based.
    pub index: u32,
    pub name: String,
    pub width: i32,
    pub height: i32,
    /// Frame-rate numerator.
    pub rate: i32,
    /// Frame-rate denominator.
    pub scale: i32,
    pub audio_rate: i32,
    pub bpm: f64,
    /// Beats per measure.
    pub beat: i32,
    /// Tempo grid offset in frames.
    pub tempo_offset: f64,
    /// Every line of the section, including the ones above.
    pub entries: Vec<Entry>,
}

impl Aup2Scene {
    /// Frames per second.
    pub fn fps(&self) -> f64 {
        if self.scale > 0 {
            f64::from(self.rate.max(1)) / f64::from(self.scale)
        } else {
            f64::from(self.rate.max(1))
        }
    }
}

/// A parsed AviUtl2 project.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Aup2Project {
    /// Project format version, e.g. `2001901`.
    pub version: u32,
    /// Scene the editor was showing.
    pub display_scene: u32,
    /// Path the file records for itself, if any.
    pub file: String,
    pub scenes: Vec<Aup2Scene>,
    pub objects: Vec<Aup2Object>,
    /// Sections this reader does not model, kept in file order.
    pub extra: Vec<(String, Vec<Entry>)>,
}

/// Resolves the documented text escapes: `\\n` becomes a newline and `\\\\` a backslash.
/// Everything else is kept literally, including a backslash before another character.
pub fn unescape(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            text.push(character);
            continue;
        }
        match characters.next() {
            Some('n') => text.push('\n'),
            Some('\\') => text.push('\\'),
            Some(other) => {
                text.push('\\');
                text.push(other);
            }
            None => text.push('\\'),
        }
    }
    text
}

/// Parses the number at the start of a value.
///
/// A static value is a decimal; an animated value starts with one. A colour such as
/// `000000` is six hex digits and must not silently become zero, so the caller checks for
/// the colour form before asking for a number; this function returns `None` for a value
/// that does not start with a number.
pub fn parse_number(value: &str) -> Option<f64> {
    let value = value.trim();
    let bytes = value.as_bytes();
    let mut end = 0;
    let mut seen_dot = false;
    let mut seen_exponent = false;
    while let Some(byte) = bytes.get(end) {
        let accepted = match byte {
            b'0'..=b'9' => true,
            b'+' | b'-' => end == 0 || matches!(bytes.get(end.wrapping_sub(1)), Some(b'e' | b'E')),
            b'.' => !seen_dot && !seen_exponent,
            b'e' | b'E' => !seen_exponent && end > 0,
            _ => false,
        };
        if !accepted {
            break;
        }
        match byte {
            b'.' => seen_dot = true,
            b'e' | b'E' => seen_exponent = true,
            _ => {}
        }
        end += 1;
    }
    value
        .get(..end)?
        .parse()
        .ok()
        .filter(|value: &f64| value.is_finite())
}

/// Whether a value is AviUtl2's colour form: exactly six hexadecimal digits.
pub fn is_color(value: &str) -> bool {
    let value = value.trim();
    value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// One section while it is being read.
struct Section {
    name: String,
    line: usize,
    entries: Vec<Entry>,
}

/// Reads an AviUtl2 project file.
pub fn parse(bytes: &[u8]) -> Result<Aup2Project, Aup2Error> {
    if bytes.len() > MAX_AUP2_BYTES {
        return Err(Aup2Error::TooLarge);
    }
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let text = std::str::from_utf8(bytes).map_err(|_| Aup2Error::NotUtf8)?;
    let mut sections = read_sections(text)?;
    if sections.len() > MAX_AUP2_SECTIONS {
        return Err(Aup2Error::TooManySections);
    }
    let mut project = Aup2Project::default();
    // Objects may be written before or after their effects; collect effect sections keyed
    // by object id and attach them after every section is known.
    let mut objects: Vec<(u32, Aup2Object)> = Vec::new();
    let mut object_ids = HashSet::new();
    let mut effects: Vec<(u32, Aup2Effect)> = Vec::new();
    for section in sections.drain(..) {
        let name = section.name.trim().to_owned();
        if name == "project" {
            apply_project(&mut project, &section.entries);
        } else if let Some(index) = name.strip_prefix("scene.") {
            let index = index.parse::<u32>().map_err(|_| Aup2Error::Syntax {
                line: section.line,
                complaint: "a scene section name must be `scene.N`",
            })?;
            project.scenes.push(scene_from(index, section.entries));
        } else if let Some((object, effect)) = name.split_once('.')
            && let (Ok(object_id), Ok(effect_id)) = (object.parse::<u32>(), effect.parse::<u32>())
        {
            effects.push((object_id, effect_from(effect_id, section.entries)));
        } else if let Ok(object_id) = name.parse::<u32>() {
            if !object_ids.insert(object_id) {
                return Err(Aup2Error::Syntax {
                    line: section.line,
                    complaint: "two object sections share one id",
                });
            }
            objects.push((object_id, object_from(object_id, section.entries)));
        } else {
            project.extra.push((name, section.entries));
        }
    }
    let object_index: HashMap<u32, usize> = objects
        .iter()
        .enumerate()
        .map(|(index, (id, _))| (*id, index))
        .collect();
    for (object_id, effect) in effects {
        let Some(&index) = object_index.get(&object_id) else {
            return Err(Aup2Error::Syntax {
                line: 0,
                complaint: "an effect section names an object that does not exist",
            });
        };
        let object = &mut objects[index].1;
        if object.effects.len() >= MAX_AUP2_EFFECTS {
            return Err(Aup2Error::TooManySections);
        }
        if object
            .effects
            .iter()
            .any(|existing| existing.id == effect.id)
        {
            return Err(Aup2Error::Syntax {
                line: 0,
                complaint: "two effect sections share one id",
            });
        }
        object.effects.push(effect);
    }
    objects.sort_by_key(|(id, _)| *id);
    for (_, object) in &mut objects {
        object.effects.sort_by_key(|effect| effect.id);
    }
    project.objects = objects.into_iter().map(|(_, object)| object).collect();
    project.scenes.sort_by_key(|scene| scene.index);
    let mut scene_indices = HashSet::new();
    for scene in &project.scenes {
        if !scene_indices.insert(scene.index) {
            return Err(Aup2Error::Syntax {
                line: 0,
                complaint: "two scene sections share one index",
            });
        }
    }
    // The frame range and the layer are required by the format; an object without them
    // cannot be placed, and inventing a position would hide a damaged file.
    for object in &project.objects {
        let has_valid_frame = object
            .entries
            .iter()
            .find(|(key, _)| key == "frame")
            .is_some_and(|(_, value)| {
                let (start, end, _) = parse_frame(value);
                start >= 0 && end >= start
            });
        if !has_valid_frame {
            return Err(Aup2Error::Syntax {
                line: 0,
                complaint: "an object has no valid frame range",
            });
        }
        let has_valid_layer = object
            .entries
            .iter()
            .find(|(key, _)| key == "layer")
            .is_some_and(|(_, value)| value.trim().parse::<i32>().is_ok_and(|layer| layer >= 0));
        if !has_valid_layer {
            return Err(Aup2Error::Syntax {
                line: 0,
                complaint: "an object has no valid layer",
            });
        }
    }
    Ok(project)
}

fn read_sections(text: &str) -> Result<Vec<Section>, Aup2Error> {
    let mut sections: Vec<Section> = Vec::new();
    let mut current: Option<Section> = None;
    let mut total_entries = 0usize;
    for (index, raw) in text.split('\n').enumerate() {
        let line_number = index + 1;
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.len() > MAX_AUP2_LINE_BYTES {
            return Err(Aup2Error::Syntax {
                line: line_number,
                complaint: "the line is too long",
            });
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(name) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            if let Some(section) = current.take() {
                sections.push(section);
            }
            if sections.len() >= MAX_AUP2_SECTIONS {
                return Err(Aup2Error::TooManySections);
            }
            current = Some(Section {
                name: name.trim().to_owned(),
                line: line_number,
                entries: Vec::new(),
            });
            continue;
        }
        let Some(section) = current.as_mut() else {
            return Err(Aup2Error::Syntax {
                line: line_number,
                complaint: "a key appears before the first section",
            });
        };
        let Some((key, value)) = line.trim_start().split_once('=') else {
            return Err(Aup2Error::Syntax {
                line: line_number,
                complaint: "a line must be `[section]` or `key=value`",
            });
        };
        let key = key.trim().to_owned();
        if key.is_empty() {
            return Err(Aup2Error::Syntax {
                line: line_number,
                complaint: "a key is empty",
            });
        }
        // A value is kept exactly as written: text items may carry meaningful leading or
        // trailing spaces, and the documented escape sequences are the only ones. Readers
        // that parse numbers or flags trim there instead.
        if section.entries.len() >= MAX_AUP2_ENTRIES_PER_SECTION
            || total_entries >= MAX_AUP2_TOTAL_ENTRIES
        {
            return Err(Aup2Error::Syntax {
                line: line_number,
                complaint: "the section has too many entries",
            });
        }
        section.entries.push((key, value.to_owned()));
        total_entries += 1;
    }
    if let Some(section) = current {
        sections.push(section);
    }
    Ok(sections)
}

fn apply_project(project: &mut Aup2Project, entries: &[Entry]) {
    let find = |key: &str| {
        entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    project.version = find("version")
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    project.display_scene = find("display.scene")
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    project.file = find("ファイル")
        .or_else(|| find("file"))
        .unwrap_or_default()
        .to_owned();
}

fn scene_from(index: u32, entries: Vec<Entry>) -> Aup2Scene {
    let find = |key: &str| {
        entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    let integer = |key: &str, fallback: i32| {
        find(key)
            .and_then(|value| value.trim().parse::<i32>().ok())
            .unwrap_or(fallback)
    };
    Aup2Scene {
        index,
        name: find("name").unwrap_or_default().to_owned(),
        width: integer("video.width", 1920),
        height: integer("video.height", 1080),
        rate: integer("video.rate", 30),
        scale: integer("video.scale", 1),
        audio_rate: integer("audio.rate", 48_000),
        bpm: find("display.tempo.bpm")
            .and_then(parse_number)
            .unwrap_or(120.0),
        beat: integer("display.tempo.beat", 4),
        tempo_offset: find("display.tempo.offset")
            .and_then(parse_number)
            .unwrap_or(0.0),
        entries,
    }
}

fn object_from(id: u32, entries: Vec<Entry>) -> Aup2Object {
    let find = |key: &str| {
        entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    let (start, end, sections) = find("frame").map_or((0, -1, Vec::new()), parse_frame);
    Aup2Object {
        id,
        layer: find("layer")
            .and_then(|value| value.trim().parse::<i32>().ok())
            .unwrap_or(0),
        start,
        end,
        focus: find("focus").is_some_and(|value| value.trim() != "0"),
        sections,
        entries,
        effects: Vec::new(),
    }
}

fn effect_from(id: u32, entries: Vec<Entry>) -> Aup2Effect {
    let name = entries
        .iter()
        .find(|(key, _)| key == "effect.name")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    let disabled = entries
        .iter()
        .any(|(key, value)| key == "effect.disable" && value.trim() != "0");
    Aup2Effect {
        id,
        name,
        entries,
        disabled,
    }
}

/// Parses `frame=start[,section…],end`. A single number means the object lasts one frame.
/// AviUtl2 puts section boundaries between the first and last frame, so the last field —
/// not the second — closes the object. A value that does not parse leaves the object
/// invalid so the caller can reject the file instead of placing it at frame zero.
fn parse_frame(value: &str) -> (i32, i32, Vec<i32>) {
    let mut numbers = Vec::new();
    for field in value.split(',') {
        let field = field.trim();
        if field.is_empty() {
            continue;
        }
        let Ok(number) = field.parse::<i32>() else {
            return (0, -1, Vec::new());
        };
        numbers.push(number);
    }
    let (Some(&start), Some(&end)) = (numbers.first(), numbers.last()) else {
        return (0, -1, Vec::new());
    };
    let sections = numbers
        .get(1..numbers.len().saturating_sub(1))
        .unwrap_or_default()
        .to_vec();
    (start, end, sections)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project shaped like the documented layout, written here rather than copied from
    /// AviUtl2 so the test owns every byte.
    const SAMPLE: &str = "\u{feff}[project]\r\nversion=2001901\r\nファイル=\r\ndisplay.scene=0\r\n\
[scene.0]\r\nscene=0\r\nname=Root\r\nvideo.width=1920\r\nvideo.height=1080\r\n\
video.rate=30\r\nvideo.scale=1\r\naudio.rate=48000\r\ndisplay.tempo.bpm=128.000000\r\n\
display.tempo.beat=3\r\ndisplay.tempo.offset=12.000000\r\n\
[0]\r\nlayer=0\r\nframe=0,29\r\n\
[0.0]\r\neffect.name=図形\r\n図形の種類=四角形\r\nサイズ=200.00\r\n縦横比=0.00\r\n\
ライン幅=4000.00\r\n色=ffffff\r\n\
[0.1]\r\neffect.name=標準描画\r\nX=10.00\r\n透明度=0.00\r\n合成モード=通常\r\n\
[1]\r\nlayer=2\r\nframe=5,40\r\nfocus=1\r\n\
[1.0]\r\neffect.name=テキスト\r\nテキスト=こんにちは\\n世界\\\\ね\r\n文字色=ff0000\r\n\
[2]\r\nlayer=1\r\nframe=0,10\r\n\
[2.0]\r\neffect.name=音声ファイル\r\nファイル=C:\\\\素材\\\\a.wav\r\n\
ループ再生=0.00\r\n[2.1]\r\neffect.name=不明な効果\r\neffect.disable=1\r\n数=1.50,2.50,直線移動,0\r\n";

    #[test]
    fn reads_the_project_and_scene_metadata() {
        let project = parse(SAMPLE.as_bytes()).expect("parse");
        assert_eq!(project.version, 2_001_901);
        assert_eq!(project.display_scene, 0);
        assert_eq!(project.scenes.len(), 1);
        let scene = &project.scenes[0];
        assert_eq!(scene.index, 0);
        assert_eq!(scene.name, "Root");
        assert_eq!((scene.width, scene.height), (1920, 1080));
        assert_eq!(scene.fps(), 30.0);
        assert_eq!(scene.audio_rate, 48_000);
        assert_eq!(scene.bpm, 128.0);
        assert_eq!(scene.beat, 3);
        assert_eq!(scene.tempo_offset, 12.0);
    }

    #[test]
    fn reads_objects_in_id_order_with_their_effects() {
        let project = parse(SAMPLE.as_bytes()).expect("parse");
        assert_eq!(project.objects.len(), 3);
        assert_eq!(project.objects[0].id, 0);
        assert_eq!(project.objects[0].layer, 0);
        assert_eq!((project.objects[0].start, project.objects[0].end), (0, 29));
        assert_eq!(project.objects[0].duration(), 30);
        assert_eq!(project.objects[0].effects.len(), 2);
        assert_eq!(project.objects[0].effects[0].name, "図形");
        assert_eq!(project.objects[0].effects[1].name, "標準描画");
        assert_eq!(
            project.objects[0].effects[0].value("サイズ"),
            Some("200.00")
        );
        assert!(project.objects[1].focus);
    }

    #[test]
    fn duplicate_scene_indices_are_rejected() {
        let data = "[project]\n[scene.0]\nscene=0\n[scene.0]\nscene=0\n";
        assert!(parse(data.as_bytes()).is_err());
    }

    #[test]
    fn duplicate_object_ids_and_missing_layers_are_rejected() {
        let duplicate = "[project]\n[0]\nlayer=0\nframe=0,1\n[0]\nlayer=1\nframe=0,1\n";
        assert!(parse(duplicate.as_bytes()).is_err());
        let missing_layer = "[project]\n[0]\nframe=0,1\n";
        assert!(parse(missing_layer.as_bytes()).is_err());
        let invalid_layer = "[project]\n[0]\nlayer=abc\nframe=0,1\n";
        assert!(parse(invalid_layer.as_bytes()).is_err());
        let conflicting_layers = "[project]\n[0]\nlayer=-1\nlayer=0\nframe=0,1\n";
        assert!(parse(conflicting_layers.as_bytes()).is_err());
    }

    #[test]
    fn rejects_section_entry_amplification() {
        let mut data = String::from("[project]\n");
        for index in 0..=MAX_AUP2_ENTRIES_PER_SECTION {
            data.push_str(&format!("k{index}=v\n"));
        }
        assert!(parse(data.as_bytes()).is_err());
    }

    #[test]
    fn values_keep_authored_spaces_while_numbers_ignore_padding() {
        let data = "[project]\n[scene.0]\nscene=0\nvideo.width= 640 \n\
                    [0]\nlayer= 1 \nframe=0,9\n\
                    [0.0]\neffect.name=テキスト\nテキスト=  A  \n文字色= ff0000 \n";
        let project = parse(data.as_bytes()).expect("parse");
        assert_eq!(project.scenes[0].width, 640);
        assert_eq!(project.objects[0].layer, 1);
        let text = project.objects[0].effects[0].text("テキスト").unwrap();
        assert_eq!(text, "  A  ");
        assert_eq!(
            project.objects[0].effects[0].value("文字色"),
            Some(" ff0000 ")
        );
    }

    #[test]
    fn a_frame_with_section_boundaries_keeps_the_last_value_as_its_end() {
        let data = "[project]\n[0]\nlayer=0\nframe=0,36,80\n\
                    [1]\nlayer=1\nframe=90,98,179\n";
        let project = parse(data.as_bytes()).expect("parse");
        assert_eq!(project.objects[0].start, 0);
        assert_eq!(project.objects[0].end, 80);
        assert_eq!(project.objects[0].sections, vec![36]);
        assert_eq!(project.objects[0].duration(), 81);
        assert_eq!(project.objects[1].end, 179);
        assert_eq!(project.objects[1].duration(), 90);
    }

    #[test]
    fn decodes_text_escapes_and_keeps_values_verbatim() {
        let project = parse(SAMPLE.as_bytes()).expect("parse");
        let text = project.objects[1].input_effect().expect("text effect");
        assert_eq!(
            text.text("テキスト").as_deref(),
            Some("こんにちは\n世界\\ね")
        );
        assert_eq!(text.value("文字色"), Some("ff0000"));
        assert!(is_color("000000"));
        assert!(!is_color("0"));
        // A colour must not be read as the number zero by accident.
        assert_eq!(parse_number("000000"), Some(0.0));
        assert_eq!(parse_number("1.50,2.50,直線移動,0"), Some(1.5));
        assert_eq!(parse_number("直線移動"), None);
    }

    #[test]
    fn a_disabled_effect_is_marked_and_animated_values_stay_raw() {
        let project = parse(SAMPLE.as_bytes()).expect("parse");
        let object = &project.objects[2];
        assert!(!object.effects[0].disabled);
        let unknown = &object.effects[1];
        assert!(unknown.disabled);
        assert_eq!(unknown.value("数"), Some("1.50,2.50,直線移動,0"));
        assert_eq!(parse_number(unknown.value("数").unwrap()), Some(1.5));
    }

    #[test]
    fn unknown_sections_and_items_survive() {
        let data =
            "[project]\nversion=2001901\n[foo.bar]\nkey=value\n[0]\nlayer=0\nframe=0,0\n[x]\n";
        // A dotted section name that is not two numbers is not an effect; a plugin may own
        // its own namespaced section and the reader must keep it instead of rejecting it.
        let project = parse(data.as_bytes()).expect("parse");
        assert_eq!(project.objects.len(), 1);
        assert_eq!(project.extra.len(), 2);
        assert_eq!(project.extra[0].0, "foo.bar");
        assert_eq!(
            project.extra[0].1[0],
            ("key".to_owned(), "value".to_owned())
        );
        let data = "[project]\nversion=2001901\n[クレジット]\n名前=誰か\n";
        let project = parse(data.as_bytes()).expect("parse");
        assert_eq!(project.extra.len(), 1);
        assert_eq!(project.extra[0].0, "クレジット");
        assert_eq!(
            project.extra[0].1[0],
            ("名前".to_owned(), "誰か".to_owned())
        );
    }

    #[test]
    fn accepts_lf_and_rejects_malformed_input() {
        let lf = SAMPLE.replace("\r\n", "\n");
        let project = parse(lf.as_bytes()).expect("LF file parses");
        assert_eq!(project.objects.len(), 3);

        assert!(matches!(parse(b"\xff\xfe"), Err(Aup2Error::NotUtf8)));
        assert!(matches!(
            parse(b"key=value"),
            Err(Aup2Error::Syntax { line: 1, .. })
        ));
        assert!(matches!(
            parse(b"[project]\nnovalue"),
            Err(Aup2Error::Syntax { line: 2, .. })
        ));
        assert!(matches!(
            parse(b"[project]\n[0]\nlayer=0\n"),
            Err(Aup2Error::Syntax { .. })
        ));
        assert!(matches!(
            parse(b"[project]\n[0]\nframe=0,0\n[0.0]\n[0.0]\n"),
            Err(Aup2Error::Syntax { .. })
        ));
        assert!(matches!(
            parse(b"[project]\n[1.0]\neffect.name=x\n"),
            Err(Aup2Error::Syntax { .. })
        ));
    }

    #[test]
    fn rejects_a_file_over_the_section_limit() {
        let mut data = String::from("[project]\n");
        for index in 0..=MAX_AUP2_SECTIONS {
            data.push_str(&format!("[x{index}]\n"));
        }
        assert!(matches!(
            parse(data.as_bytes()),
            Err(Aup2Error::TooManySections)
        ));
    }
}
