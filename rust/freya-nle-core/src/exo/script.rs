//! AviUtl ExEdit script files (`.anm`, `.obj`, `.cam`, `.tra`, `.scn`, and the ExEdit2
//! `*2` variants).
//!
//! A script file is a Lua program preceded by a header of `--` directive comments. Each
//! `@name` line starts one entry (animation effect, custom object, camera, scene change, or
//! interpolation), and the directives between an entry line and its code declare the
//! parameters that entry shows in AviUtl's dialog. The parameter model — not the Lua body —
//! is what a reader needs to give a preserved ExEdit object meaningful controls.
//!
//! The directive grammar is taken from ExEdit's own documentation (`lua.txt`) and confirmed
//! against the ExEdit2 2.1.16 binary, which parses these files in
//! `Effect::ScriptFileParser::loadScriptFile` and builds one `Effect::EffectItemNumber`
//! per track:
//!
//! | directive | fields |
//! | --- | --- |
//! | `--trackN:label,min,max,default,step,scale` | numeric trackbar; `step` defaults to `0.1`, `scale` to `1` |
//! | `--trackN:label,min,max,default` | the same with `step` omitted |
//! | `--track@var:label,min,max,default,step,zero-label,scale` | ExEdit2: named track with a label for zero and a slider multiplier |
//! | `--checkN:label,default` | checkbox |
//! | `--dialog:label,expr;label,expr;…` | one value input per `;`-separated item; a label ending in `/chk`, `/col`, `/fig` selects a checkbox, colour, or figure picker, and the expression is `var=default` (often `local var=…`) |
//! | `--color:0xRRGGBB` | colour variable `color` |
//! | `--file:` | file variable `file` |
//! | `--param:key=value;…` or `--param:default` | raw parameter block, at most 255 bytes |
//! | `--speed:accelerate,decelerate` | `.tra`: easing checkbox defaults |
//! | `--twopoint` | `.tra`: ignore midpoints |
//!
//! ExEdit2 adds entry-level markers — `--label:category`, `--group:label,open`,
//! `--filter`, `--timecontrol`, `--value@var:label,{…}`, `--setanchor`, `--rotation`,
//! `--point`, `--line` — which are recorded but do not describe parameters.
//!
//! Entries may also be *split*: ExEdit resolves `@名称` files by filename, and the
//! ExEdit ecosystem convention (`.anm` + `.obj` pairs under the same `@` stem) keeps
//! several related entries in one file. This module keeps every entry with its own
//! parameter set, so callers can match an imported object to the entry its script
//! identifier names.
//!
//! Encodings mirror the object-file reader: classic packs write the ANSI code page
//! (GBK for the Chinese pack, CP932 for a stock Japanese install), ExEdit2 writes UTF-8,
//! and hand-edited files may be UTF-8.

use super::encoding::TextEncoding;
use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptFormat {
    Classic,
    ExEdit2,
}

/// Upper bound on entries, so a malformed file cannot make the parser allocate without bound.
pub const MAX_ENTRIES: usize = 10_000;
/// Largest script file this parser reads (bytes).
pub const MAX_SCRIPT_BYTES: usize = 8 * 1024 * 1024;

/// What one `--track` directive describes.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptTrack {
    /// Name the value is reachable under: `track0`, or the group name of `--track@group:`.
    pub lua_name: String,
    /// Label shown in the dialog, e.g. `振幅`.
    pub label: String,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    /// Value change unit; `0.1` when the directive omitted it.
    pub step: f64,
    /// Slider multiplier; `1.0` when omitted.
    pub scale: f64,
    /// Text displayed in place of the number zero in ExEdit2 named tracks.
    pub zero_label: String,
}

/// What one `--check` directive describes.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptCheck {
    pub lua_name: String,
    pub label: String,
    pub default: bool,
}

/// The widget kind a `--dialog` item selects by its label suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKind {
    /// A numeric input.
    Value,
    /// A checkbox (`/chk`).
    Check,
    /// A colour picker (`/col`).
    Color,
    /// A figure picker (`/fig`).
    Figure,
}

/// What one `--dialog` item describes.
#[derive(Debug, Clone, PartialEq)]
pub struct DialogParam {
    pub label: String,
    /// Widget selected by the label suffix.
    pub kind: DialogKind,
    /// Lua variable the value is stored in; `local x=…` declarations strip the `local`.
    pub lua_name: String,
    /// Default value expression, e.g. `100`, `0xffffff`, `"四边形"`, `{}`.
    pub default: String,
}

/// One `@name` entry: a parameter description for one script-backed effect or object.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScriptEntry {
    /// Entry name after `@`; ExEdit shows this in its menus.
    pub name: String,
    /// `--track` directives in file order.
    pub tracks: Vec<ScriptTrack>,
    /// `--check` directives in file order.
    pub checks: Vec<ScriptCheck>,
    /// `--dialog` items in file order.
    pub dialog: Vec<DialogParam>,
    /// `--color:0xRRGGBB`.
    pub color: Option<u32>,
    /// `--file:` — present or not; the Lua variable is always `file`.
    pub file: bool,
    /// `--param` block, verbatim.
    pub param: Option<String>,
    /// `--speed:accelerate,decelerate` (`.tra` only).
    pub speed: Option<(bool, bool)>,
    /// `--twopoint` (`.tra` only).
    pub two_point: bool,
    /// ExEdit2 entry markers: `--label:…`, `--group:…`, `--filter`, `--timecontrol`,
    /// `--value@…`, `--setanchor`, `--rotation`, `--point`, `--line`, etc.
    pub markers: Vec<String>,
    body: Range<usize>,
}

impl ScriptEntry {
    /// The Lua body within the decoded text returned by `ScriptFile::parse_with_source`.
    pub fn source<'a>(&self, text: &'a str) -> Option<&'a str> {
        text.get(self.body.clone())
    }

    /// Whether the entry declares anything a settings dialog could show.
    pub fn has_parameters(&self) -> bool {
        !(self.tracks.is_empty()
            && self.checks.is_empty()
            && self.dialog.is_empty()
            && self.color.is_none()
            && !self.file
            && self.param.is_none())
    }
}

/// A parsed script file.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptFile {
    pub encoding: TextEncoding,
    /// Entries in file order.
    pub entries: Vec<ScriptEntry>,
}

impl ScriptFile {
    /// Parses a script file, detecting its text encoding like the object-file reader.
    ///
    /// A file with no `@` entries yields a single anonymous entry, because a script file
    /// that registers one effect does not need an `@` line (ExEdit registers it under the
    /// file name).
    pub fn parse(bytes: &[u8]) -> Self {
        Self::parse_with_source(bytes, ScriptFormat::Classic).0
    }

    /// Decodes once and returns the parsed entries and their original Lua source together.
    pub fn parse_with_source(bytes: &[u8], format: ScriptFormat) -> (Self, String) {
        Self::parse_with_classic_encoding(bytes, format, None)
    }

    /// Uses the configured classic package encoding when available. ExEdit2 files
    /// and UTF-8 files with a BOM always use UTF-8.
    pub fn parse_with_classic_encoding(
        bytes: &[u8],
        format: ScriptFormat,
        classic_encoding: Option<TextEncoding>,
    ) -> (Self, String) {
        if bytes.len() > MAX_SCRIPT_BYTES {
            return (
                Self {
                    encoding: TextEncoding::default(),
                    entries: Vec::new(),
                },
                String::new(),
            );
        }
        let bom = bytes.starts_with(b"\xef\xbb\xbf");
        let encoding = if bom || format == ScriptFormat::ExEdit2 {
            TextEncoding::Utf8
        } else {
            classic_encoding.unwrap_or_else(|| TextEncoding::detect(bytes))
        };
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
        let text = encoding.decode(bytes);
        let entries = parse_entries(&text, format);
        (Self { encoding, entries }, text)
    }

    /// The entry with the given `@` name, if the file has it.
    pub fn entry(&self, name: &str) -> Option<&ScriptEntry> {
        self.entries.iter().find(|entry| entry.name == name)
    }
}

/// One line's worth of scanner state: which entry directives belong to.
#[derive(Debug, Default)]
struct EntryBuilder {
    current: Option<ScriptEntry>,
    entries: Vec<ScriptEntry>,
}

impl EntryBuilder {
    /// Starts a new entry at an `@` line, finishing any open one.
    fn begin(&mut self, name: &str, start: usize, body_start: usize) {
        self.finish(start);
        self.current = Some(ScriptEntry {
            name: name.to_owned(),
            body: body_start..body_start,
            ..ScriptEntry::default()
        });
    }

    fn finish(&mut self, end: usize) {
        if let Some(mut entry) = self.current.take() {
            entry.body.end = end;
            self.entries.push(entry);
        }
    }

    /// Adds a directive to the open entry, opening one when the file starts with directives.
    fn entry_mut(&mut self) -> &mut ScriptEntry {
        self.current.get_or_insert_with(ScriptEntry::default)
    }
}

fn parse_entries(text: &str, format: ScriptFormat) -> Vec<ScriptEntry> {
    let mut builder = EntryBuilder::default();
    let mut lex = LexState::Normal;
    let mut in_header = true;
    let mut offset = 0;
    for raw in text.split_inclusive('\n') {
        let start = offset;
        offset += raw.len();
        let line = raw.trim_end();
        if lex == LexState::Normal {
            if let Some(name) = line
                .strip_prefix('@')
                .filter(|name| !name.trim().is_empty())
            {
                builder.begin(name.trim(), start, offset);
                if builder.entries.len() == MAX_ENTRIES {
                    return builder.entries;
                }
                in_header = true;
                continue;
            }
            if in_header && let Some(directive) = line.strip_prefix("--") {
                apply_directive(&mut builder, directive, format);
            }
        }
        let (next, has_code) = lex.scan(line.as_bytes());
        lex = next;
        in_header &= !has_code;
    }
    if builder.current.is_none() && builder.entries.is_empty() {
        builder.entry_mut();
    }
    builder.finish(text.len());
    builder.entries
}

/// Only the Lua lexical state that can hide an `@` or a `--track` on the next line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LexState {
    Normal,
    Long(usize),
    Quoted(u8),
}

impl LexState {
    fn scan(mut self, mut line: &[u8]) -> (Self, bool) {
        let mut has_code = false;
        while let Some((&byte, rest)) = line.split_first() {
            match self {
                Self::Long(level) => {
                    if byte == b']'
                        && let Some((closing, len)) = long_delimiter(line, b']')
                        && closing == level
                    {
                        self = Self::Normal;
                        line = &line[len..];
                        continue;
                    }
                }
                Self::Quoted(quote) => {
                    if byte == b'\\' {
                        if rest.is_empty() {
                            return (self, has_code); // Lua escaped newline.
                        }
                        line = &rest[1..];
                        continue;
                    }
                    if byte == quote {
                        self = Self::Normal;
                    }
                }
                Self::Normal => {
                    let (delimiter, comment) = if let Some(comment) = line.strip_prefix(b"--") {
                        (comment, true)
                    } else {
                        (line, false)
                    };
                    if let Some((level, len)) = long_delimiter(delimiter, b'[') {
                        has_code |= !comment;
                        self = Self::Long(level);
                        line = &delimiter[len..];
                        continue;
                    }
                    if comment {
                        return (Self::Normal, has_code);
                    }
                    has_code |= !byte.is_ascii_whitespace();
                    if matches!(byte, b'\'' | b'"') {
                        self = Self::Quoted(byte);
                    }
                }
            }
            line = rest;
        }
        if matches!(self, Self::Quoted(_)) {
            self = Self::Normal; // Unescaped newline in a short Lua string.
        }
        (self, has_code)
    }
}

fn long_delimiter(bytes: &[u8], bracket: u8) -> Option<(usize, usize)> {
    let rest = bytes.strip_prefix(&[bracket])?;
    let level = rest.iter().take_while(|&&byte| byte == b'=').count();
    (rest.get(level) == Some(&bracket)).then_some((level, level + 2))
}

/// Parses one directive body (after `--`), storing what it describes on the open entry.
fn apply_directive(builder: &mut EntryBuilder, directive: &str, format: ScriptFormat) {
    // The directive name runs to `:` or `@`; `--track@group:` groups the parameter under a
    // Lua variable, `--track0:` numbers it. Classic directives carry the index in the name
    // (`--track0`, `--check3`), so the keyword is the leading alphabetic part and the rest
    // is the slot the value lives in.
    let (name, rest) = directive.split_once(':').unwrap_or((directive, ""));
    let (slot_name, group) = name.split_once('@').unwrap_or((name, ""));
    let (keyword, index) = slot_name.split_at(
        slot_name
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(slot_name.len()),
    );
    let keyword = keyword.trim_end();
    let body = rest.trim_start();
    // `--track0` keeps its whole name as the Lua variable; `--track@ratio` uses the group.
    let slot = if group.is_empty() && !index.is_empty() {
        name
    } else {
        group
    };
    // `--twopoint` is a flag with no colon: it must not fall through to the marker branch
    // below, which would swallow it.
    if keyword == "twopoint" {
        builder.entry_mut().two_point = true;
        return;
    }
    // Unknown `--` lines are ordinary Lua comments — the corpus comments out code as
    // `--end`, `--if obj.time…` and writes prose as `-- 本スクリプト…`, none of which are
    // directives. Only keywords AviUtl's own script files use are recorded as markers, so
    // prose never pollutes the parameter model.
    if !is_known_keyword(keyword) {
        return;
    }
    if body.is_empty()
        && keyword != "file"
        && keyword != "dialog"
        && !matches!(keyword, "label" | "group")
    {
        // `--file:` legitimately has an empty body; a flag directive such as `--filter`
        // never carries one. Everything else with nothing to read is still recorded, so a
        // future grammar extension does not disappear silently.
        if !keyword.is_empty() {
            builder.entry_mut().markers.push(format!("--{name}"));
        }
        return;
    }
    match keyword {
        "track" => parse_track(
            builder,
            slot,
            body,
            format == ScriptFormat::ExEdit2 && !group.is_empty(),
        ),
        "check" => parse_check(builder, slot, body),
        "dialog" => parse_dialog(builder, body),
        "color" => {
            if let Some(color) = parse_color(body) {
                builder.entry_mut().color = Some(color);
            }
        }
        "file" => {
            builder.entry_mut().file = true;
        }
        "param" => {
            builder.entry_mut().param = Some(body.to_owned());
        }
        "speed" => {
            // Two comma-separated 0/1 defaults: acceleration, deceleration.
            let mut fields = body.split(',');
            let first = fields.next().unwrap_or("0");
            let second = fields.next().unwrap_or("0");
            builder.entry_mut().speed = Some((flag(first), flag(second)));
        }
        _ => {
            // A known marker keyword that is not a parameter: `--label:category`,
            // `--group:label,open`, `--filter`, `--timecontrol`, `--value@var:label,{…}`,
            // `--setanchor`, `--rotation`, `--point`, `--line`. Kept verbatim so the
            // information is not lost, without interpreting it.
            builder.entry_mut().markers.push(format!(
                "--{name}{}",
                if rest.is_empty() {
                    String::new()
                } else {
                    format!(":{rest}")
                }
            ));
        }
    }
}

/// Whether `keyword` is a directive AviUtl itself writes. Anything else after `--` is a
/// Lua comment: the corpus comments out code (`--end`, `--if …`) and writes prose
/// (`-- 本スクリプトの使用には…`), and treating those as directives would record noise.
fn is_known_keyword(keyword: &str) -> bool {
    matches!(
        keyword,
        "track"
            | "check"
            | "dialog"
            | "color"
            | "file"
            | "param"
            | "speed"
            | "twopoint"
            | "label"
            | "group"
            | "filter"
            | "timecontrol"
            | "value"
            | "setanchor"
            | "rotation"
            | "point"
            | "line"
            | "select"
            | "font"
            | "figure"
            | "trackgroup"
    )
}

/// `--trackN:label,min,max,default[,step[,scale]]` or `--track@group:…`.
///
/// The field order is ExEdit's documented `名称,最小値,最大値,標準値,移動単位` and the
/// constructor the ExEdit2 binary calls stores them in the same order
/// (`Effect::EffectItemNumber` at `0x1401b3370`: minimum, maximum, default, unit). `step`
/// defaults to `0.1` and `scale` to `1.0`, both observed as the constants the binary falls
/// back to when the directive ends early.
fn parse_track(builder: &mut EntryBuilder, slot: &str, body: &str, has_zero_label: bool) {
    fn finite(field: &str) -> Option<f64> {
        field.parse::<f64>().ok().filter(|value| value.is_finite())
    }
    let mut fields = body.split(',').map(str::trim);
    let label = fields.next().unwrap_or_default();
    let (Some(min), Some(max), Some(default)) = (
        fields.next().and_then(finite),
        fields.next().and_then(finite),
        fields.next().and_then(finite),
    ) else {
        return;
    };
    let step = fields
        .next()
        .and_then(finite)
        .filter(|step| *step > 0.0)
        .unwrap_or(0.1);
    let zero_label = if has_zero_label {
        fields.next().unwrap_or_default()
    } else {
        ""
    };
    let scale = fields.next().and_then(finite).unwrap_or(1.0);
    builder.entry_mut().tracks.push(ScriptTrack {
        lua_name: slot.to_owned(),
        label: label.to_owned(),
        min,
        max,
        default,
        step,
        scale,
        zero_label: zero_label.to_owned(),
    });
}

/// `--checkN:label,default`.
fn parse_check(builder: &mut EntryBuilder, slot: &str, body: &str) {
    let mut fields = body.split(',');
    let Some(label) = fields.next().map(|label| label.trim()) else {
        return;
    };
    let default = flag(fields.next().unwrap_or("0"));
    builder.entry_mut().checks.push(ScriptCheck {
        lua_name: slot.to_owned(),
        label: label.to_owned(),
        default,
    });
}

/// Accept a single literal string or table, never a call or computed field.
/// Inspect the Lua parser's flat arena without executing the default.
pub fn is_dialog_literal(source: &str) -> bool {
    use luna_core::frontend::ast::{Expr, Stat, UnOp};
    use luna_core::frontend::parser::parse;
    use luna_core::version::LuaVersion;

    let Ok(chunk) = parse(format!("return {source}").as_bytes(), LuaVersion::Lua51) else {
        return false;
    };
    let [Stat::Return { exprs, .. }] = chunk.stats.as_slice() else {
        return false;
    };
    matches!(exprs.as_slice(), [id] if matches!(chunk.expr(*id), Expr::Table { .. } | Expr::Str(_)))
        && chunk.exprs.iter().all(|expr| match expr {
            Expr::Nil
            | Expr::True
            | Expr::False
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::Str(_)
            | Expr::Table { .. } => true,
            Expr::UnOp {
                op: UnOp::Neg,
                operand,
                ..
            } => {
                matches!(chunk.expr(*operand), Expr::Int(_) | Expr::Float(_))
            }
            _ => false,
        })
}

/// Separate ExEdit dialog fields without cutting through Lua strings or tables.
pub fn dialog_items(block: &str) -> impl Iterator<Item = &str> {
    split_dialog(block, false)
}

fn split_dialog(block: &str, labelled: bool) -> impl Iterator<Item = &str> {
    let mut rest = block;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let bytes = rest.as_bytes();
        let mut state = LexState::Normal;
        let mut depth = 0usize;
        // Directive labels are plain text, not Lua. A malformed field without
        // a comma must not swallow the next label either.
        let mut i = if labelled {
            rest.find([',', ';']).unwrap_or(bytes.len())
        } else {
            0
        };
        while i < bytes.len() {
            let byte = bytes[i];
            match state {
                LexState::Quoted(quote) => {
                    if byte == b'\\' {
                        i += 1;
                    } else if byte == quote {
                        state = LexState::Normal;
                    }
                }
                LexState::Long(level) => {
                    if let Some((closing, len)) = long_delimiter(&bytes[i..], b']')
                        && closing == level
                    {
                        state = LexState::Normal;
                        i += len - 1;
                    }
                }
                LexState::Normal => match byte {
                    b'\'' | b'"' => state = LexState::Quoted(byte),
                    b'[' => {
                        if let Some((level, len)) = long_delimiter(&bytes[i..], b'[') {
                            state = LexState::Long(level);
                            i += len - 1;
                        } else {
                            depth += 1;
                        }
                    }
                    b'{' | b'(' => depth += 1,
                    b'}' | b')' | b']' => depth = depth.saturating_sub(1),
                    b';' if depth == 0 => {
                        let item = &rest[..i];
                        rest = &rest[i + 1..];
                        return Some(item);
                    }
                    _ => (),
                },
            }
            i += 1;
        }
        Some(std::mem::take(&mut rest))
    })
}

/// `--dialog:label,expr;label,expr;…` — one input per `;`-separated item.
fn parse_dialog(builder: &mut EntryBuilder, body: &str) {
    for item in split_dialog(body, true) {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let Some((label_part, expr)) = item.split_once(',') else {
            continue;
        };
        let label = label_part.trim();
        let expr = expr.trim();
        // A label ending in `/chk`, `/col`, or `/fig` selects that widget; the suffix is
        // stripped from the displayed label. `rsplit_once` yields (label, suffix).
        let (kind, label) = match label.rsplit_once('/') {
            Some((head, "chk")) => (DialogKind::Check, head),
            Some((head, "col")) => (DialogKind::Color, head),
            Some((head, "fig")) => (DialogKind::Figure, head),
            _ => (DialogKind::Value, label),
        };
        // The expression is `var=default` or `local var=default`; the value the object
        // file later stores under `param=` repeats this text, so it is kept verbatim.
        let (lua_name, default) = match expr.split_once('=') {
            Some((variable, default)) => {
                let variable = variable.trim();
                let variable = variable.strip_prefix("local ").unwrap_or(variable).trim();
                (variable.to_owned(), default.trim().to_owned())
            }
            None => (String::new(), expr.to_owned()),
        };
        builder.entry_mut().dialog.push(DialogParam {
            label: label.to_owned(),
            kind,
            lua_name,
            default,
        });
    }
}

/// `0xffffff` — six or eight hex digits.
fn parse_color(body: &str) -> Option<u32> {
    let body = body.trim();
    let body = ['\'', '"']
        .into_iter()
        .find_map(|q| body.strip_prefix(q)?.strip_suffix(q))
        .unwrap_or(body);
    let body = body
        .strip_prefix("0x")
        .or_else(|| body.strip_prefix("0X"))
        .unwrap_or(body);
    if body.len() < 6 || body.len() > 8 || !body.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(body, 16).ok()
}

/// `0`/`1` text to bool; anything non-zero is true the way ExEdit reads it.
fn flag(value: &str) -> bool {
    value.trim().parse::<i64>().map(|v| v != 0).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `exedit.anm`'s @震える entry, the way the Japanese pack writes it (CP932 content in
    /// UTF-8 for the test), plus one ExEdit2-style grouped entry.
    const SAMPLE: &str = "@震える\r\n--track0:振幅,0,500,5\r\n--track1:角度,0,180,10\r\n--track2:間隔,0,100,0\r\nif( obj.track2 == 0 ) then\r\n\tobj.ox = obj.ox+rand(-obj.track0,obj.track0,0)\r\nend\r\n\r\n@メッシュ変形\r\n--label:変形\r\n--track@ratio:変形率,0,100,100\r\n--group:詳細設定,false\r\n--value@pos:座標,{}\r\n--filter\r\nlocal x = ratio\r\n";

    #[test]
    fn parses_classic_and_grouped_entries() {
        let file = ScriptFile::parse(SAMPLE.as_bytes());
        assert_eq!(file.entries.len(), 2);

        let shaking = file.entry("震える").unwrap();
        assert_eq!(shaking.tracks.len(), 3);
        assert_eq!(shaking.tracks[0].label, "振幅");
        assert_eq!(shaking.tracks[0].lua_name, "track0");
        assert_eq!(shaking.tracks[0].min, 0.0);
        assert_eq!(shaking.tracks[0].max, 500.0);
        assert_eq!(shaking.tracks[0].default, 5.0);
        // Step omitted: the binary falls back to 0.1.
        assert_eq!(shaking.tracks[0].step, 0.1);
        assert_eq!(shaking.tracks[1].label, "角度");
        assert_eq!(shaking.tracks[1].max, 180.0);
        assert!(shaking.has_parameters());

        let mesh = file.entry("メッシュ変形").unwrap();
        assert_eq!(mesh.tracks[0].lua_name, "ratio");
        assert_eq!(mesh.tracks[0].default, 100.0);
        // ExEdit2 markers are kept verbatim, not interpreted.
        assert!(mesh.markers.iter().any(|m| m == "--label:変形"));
        assert!(mesh.markers.iter().any(|m| m == "--group:詳細設定,false"));
        assert!(mesh.markers.iter().any(|m| m.contains("--value@pos")));
        assert!(mesh.markers.iter().any(|m| m == "--filter"));
    }

    #[test]
    fn parses_dialog_check_color_file_and_param() {
        // From exedit.anm's 破片飛散 and the custom-object conventions in lua.txt.
        let text = "@破片\r\n--track0:サイズ,size2=50\r\n--check0:緩動,1\r\n--dialog:色/col,col=0xffffff;図形/fig,fig=\"円\";スイッチ/chk,local sw=0;数値,num={-100,-100,100,-100}\r\n--param:dx=10;dy=20;\r\n";
        // --track0 without three numbers is skipped rather than guessed at; the rest parses.
        let file = ScriptFile::parse(text.as_bytes());
        let entry = &file.entries[0];
        assert!(entry.tracks.is_empty());
        assert_eq!(entry.checks.len(), 1);
        assert_eq!(entry.checks[0].label, "緩動");
        assert!(entry.checks[0].default);

        // A dialog with all four widget kinds.
        let text = "@d\r\n--dialog:座標,pos={-100,-100,100,-100};細分,div=8;色/col,col=0xffffff;図/fig,fig=\"四角\";反転/chk,dir=0;\r\n";
        let entry = &ScriptFile::parse(text.as_bytes()).entries[0];
        assert_eq!(entry.dialog.len(), 5);
        assert_eq!(entry.dialog[0].kind, DialogKind::Value);
        assert_eq!(entry.dialog[0].lua_name, "pos");
        assert_eq!(entry.dialog[0].default, "{-100,-100,100,-100}");
        assert_eq!(entry.dialog[2].kind, DialogKind::Color);
        assert_eq!(entry.dialog[3].kind, DialogKind::Figure);
        assert_eq!(entry.dialog[4].kind, DialogKind::Check);
        assert_eq!(entry.dialog[4].lua_name, "dir");

        let text = "@扇形\r\n--color:0xffffff\r\n--file:\r\n";
        let entry = &ScriptFile::parse(text.as_bytes()).entries[0];
        assert_eq!(entry.color, Some(0xff_ff_ff));
        assert!(entry.file);
        assert_eq!(parse_color("\"0x000000\""), Some(0));
        assert_eq!(parse_color("'0Xff0001'"), Some(0xff0001));
        assert_eq!(parse_color("\"0x000000'"), None);

        let text = "@tra\r\n--twopoint\r\n--param:100\r\n--speed:1,0\r\n";
        let entry = &ScriptFile::parse(text.as_bytes()).entries[0];
        assert!(entry.two_point);
        assert_eq!(entry.param.as_deref(), Some("100"));
        assert_eq!(entry.speed, Some((true, false)));
    }

    #[test]
    fn long_comment_prose_does_not_open_entries() {
        // @CrushPNG.anm documents its usage inside a --[[ ]] block; those lines must not
        // become entries, while the real @ lines outside it must.
        let text = "--[[\r\n@CrushPNG.anm(v1.01)\r\n@フィルタリング : フィルタをかける\r\n]]\r\n@RealEntry\r\n--track0:半径,0,100,10\r\n";
        let file = ScriptFile::parse(text.as_bytes());
        assert_eq!(file.entries.len(), 1);
        assert_eq!(file.entries[0].name, "RealEntry");
        assert_eq!(file.entries[0].tracks.len(), 1);
    }

    #[test]
    fn lua_strings_and_comments_do_not_split_or_rewrite_entry_source() {
        let body = "local a = [=[\n@fake\n--track0:Fake,0,1,0\n]=]\n--[==[\n]]\n@still a comment\n]==]\n-- text mentioning --[[\nreturn 5 -- ]]\n";
        let input = format!("\u{feff}@Actual\r\n{body}@Next\nreturn 6\n");
        let (file, source) = ScriptFile::parse_with_source(input.as_bytes(), ScriptFormat::Classic);
        assert_eq!(file.entries.len(), 2);
        assert_eq!(file.entries[0].source(&source), Some(body));
        assert!(file.entries[0].tracks.is_empty());
        assert_eq!(file.entries[1].source(&source), Some("return 6\n"));
    }

    #[test]
    fn directives_stop_at_code_and_resume_at_the_next_entry() {
        let text = "--[[\n--param:99\n]]\n--param:2\nreturn obj.getpoint('param')\n--param:9\n@Next\n--param:3\n--[[ note ]] return 3\n--param:8\n";
        let (file, source) = ScriptFile::parse_with_source(text.as_bytes(), ScriptFormat::Classic);
        assert_eq!(file.entries.len(), 2);
        assert_eq!(file.entries[0].param.as_deref(), Some("2"));
        assert_eq!(
            file.entries[0].source(&source),
            text.split_once("@Next").map(|v| v.0)
        );
        assert_eq!(file.entries[1].param.as_deref(), Some("3"));
    }

    #[test]
    fn configured_classic_encoding_preserves_ambiguous_names_but_not_for_utf8_formats() {
        let cp932 = b"@\x90\x55\x95\x9d\nreturn 42\n";
        assert_eq!(ScriptFile::parse(cp932).encoding, TextEncoding::Gbk);
        let classic = Some(TextEncoding::ShiftJis);
        let (file, _) =
            ScriptFile::parse_with_classic_encoding(cp932, ScriptFormat::Classic, classic);
        assert!(file.entry("振幅").is_some());
        for (bytes, format) in [
            ("\u{feff}@振幅\n".as_bytes(), ScriptFormat::Classic),
            ("@振幅\n".as_bytes(), ScriptFormat::ExEdit2),
        ] {
            let (file, _) = ScriptFile::parse_with_classic_encoding(bytes, format, classic);
            assert_eq!(file.encoding, TextEncoding::Utf8);
            assert!(file.entry("振幅").is_some());
        }
    }

    #[test]
    fn exedit2_named_tracks_read_the_zero_label_before_the_slider_multiplier() {
        let input = b"--track@angle:Angle,-180,180,0,0.1,Off,0.5\n--track0:Invalid,NaN,10,0\n--dialog:Scale,localScale=1;Rate,local rate=2\n";
        let (file, _) = ScriptFile::parse_with_source(input, ScriptFormat::ExEdit2);
        let entry = &file.entries[0];
        assert_eq!(entry.tracks.len(), 1);
        assert_eq!(entry.tracks[0].zero_label, "Off");
        assert_eq!(entry.tracks[0].scale, 0.5);
        assert_eq!(entry.dialog[0].lua_name, "localScale");
        assert_eq!(entry.dialog[1].lua_name, "rate");
    }

    #[test]
    fn a_file_without_entry_lines_yields_one_anonymous_entry() {
        // lua.txt: a script registering one effect under its file name omits the @ line.
        let text = "--track0:速度,-10,10,10\r\nobj.ox = obj.ox + obj.track0*obj.time\r\n";
        let file = ScriptFile::parse(text.as_bytes());
        assert_eq!(file.entries.len(), 1);
        assert_eq!(file.entries[0].name, "");
        assert_eq!(file.entries[0].tracks[0].default, 10.0);
    }

    #[test]
    fn decodes_the_ansi_code_pages_like_the_object_reader() {
        // A script header as a stock Japanese install writes it: the track label 振幅 plus a
        // kana comment, so the detector's kana rule can tell CP932 from GBK the same way it
        // does for object files. Without the kana, both double-byte maps decode cleanly and
        // the tie falls to GBK, which reads the kanji as mojibake.
        // `@エフェクト` and `振幅` as CP932 bytes: \x83\x47… is the kana the detector keys on.
        let cp932 = b"@\x83\x47\x83\x74\x83\x46\x83\x4e\x83\x67\r\n--track0:\x90\x55\x95\x9d,0,500,5\r\nobj.ox=0\r\n";
        let file = ScriptFile::parse(cp932);
        assert_eq!(file.encoding, TextEncoding::ShiftJis);
        assert_eq!(file.entries[0].name, "エフェクト");
        assert_eq!(file.entries[0].tracks[0].label, "振幅");
        // The same label as the Chinese pack writes it — `振幅` as real GBK bytes, so the
        // detector sees GBK rather than the valid-UTF-8 path a `format!` string takes.
        let mut gbk = b"@xiaoguo\r\n--track0:".to_vec();
        gbk.extend_from_slice(&[0xd5, 0xf1, 0xb7, 0xf9]);
        gbk.extend_from_slice(b",0,500,5\r\nobj.ox=0\r\n");
        let file = ScriptFile::parse(&gbk);
        assert_eq!(file.encoding, TextEncoding::Gbk);
        assert_eq!(file.entries[0].tracks[0].label, "振幅");
    }
}
