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
//! | `--track@var:label,…` | ExEdit2: the group name becomes the Lua variable |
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
    /// Display multiplier; `1.0` when omitted.
    pub scale: f64,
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
    /// `--value@…`, `--setanchor`, `--rotation`, `--point`, `--line`, and anything else
    /// this build does not model, kept verbatim.
    pub markers: Vec<String>,
}

impl ScriptEntry {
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
        let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
        let encoding = TextEncoding::detect(bytes);
        let text = encoding.decode(bytes);
        Self {
            encoding,
            entries: parse_entries(&text),
        }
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
    /// Depth of Lua long comments (`--[[ ]]`); `@` and directives inside them are prose.
    long_comment: usize,
}

impl EntryBuilder {
    /// Starts a new entry at an `@` line, finishing any open one.
    fn begin(&mut self, name: &str) {
        self.finish();
        self.current = Some(ScriptEntry {
            name: name.to_owned(),
            ..ScriptEntry::default()
        });
    }

    fn finish(&mut self) {
        if let Some(entry) = self.current.take() {
            self.entries.push(entry);
        }
    }

    /// Adds a directive to the open entry, opening one when the file starts with directives.
    fn entry_mut(&mut self) -> &mut ScriptEntry {
        self.current.get_or_insert_with(ScriptEntry::default)
    }
}

fn parse_entries(text: &str) -> Vec<ScriptEntry> {
    let mut builder = EntryBuilder::default();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').trim_end();
        // Track long comments so prose like "@フィルタリング : …" inside a --[[ ]] block
        // does not open an entry. Counts per line handle both one-line blocks and blocks
        // whose opening and closing delimiters sit on separate lines.
        builder.long_comment = builder
            .long_comment
            .saturating_add(line.matches("--[[").count())
            .saturating_sub(line.matches("]]").count());
        if builder.long_comment > 0 || line.is_empty() {
            continue;
        }
        if let Some(name) = line.strip_prefix('@').filter(|name| !name.is_empty()) {
            // AviUtl's own parser reads the entry name to the line end; leading/trailing
            // spaces are not meaningful, but interior text is kept as-is.
            builder.begin(name.trim());
            continue;
        }
        if let Some(directive) = line.strip_prefix("--") {
            apply_directive(&mut builder, directive);
        }
    }
    builder.finish();
    builder.entries.truncate(MAX_ENTRIES);
    builder.entries
}

/// Parses one directive body (after `--`), storing what it describes on the open entry.
fn apply_directive(builder: &mut EntryBuilder, directive: &str) {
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
        "track" => parse_track(builder, slot, body),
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
        "twopoint" => {
            builder.entry_mut().two_point = true;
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
fn parse_track(builder: &mut EntryBuilder, slot: &str, body: &str) {
    let fields = body.split(',').collect::<Vec<_>>();
    let Some(label) = fields.first().map(|label| label.trim()) else {
        return;
    };
    let numbers = fields[1..]
        .iter()
        .map(|field| field.trim().parse::<f64>().ok())
        .collect::<Vec<Option<f64>>>();
    let Some(Some(min)) = numbers.first() else {
        return;
    };
    let Some(Some(max)) = numbers.get(1) else {
        return;
    };
    let Some(Some(default)) = numbers.get(2) else {
        return;
    };
    let step = numbers
        .get(3)
        .and_then(|value| value.filter(|step| *step > 0.0))
        .unwrap_or(0.1);
    let scale = numbers.get(4).copied().flatten().unwrap_or(1.0);
    builder.entry_mut().tracks.push(ScriptTrack {
        // Classic scripts number tracks (`track0`); ExEdit2 groups name them. An unslotted
        // `--track:` is recorded with an empty name rather than dropped.
        lua_name: if slot.is_empty() {
            String::new()
        } else {
            slot.to_owned()
        },
        label: label.to_owned(),
        min: *min,
        max: *max,
        default: *default,
        step,
        scale,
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

/// `--dialog:label,expr;label,expr;…` — one input per `;`-separated item.
fn parse_dialog(builder: &mut EntryBuilder, body: &str) {
    for item in body.split(';') {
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
                let variable = variable.trim().strip_prefix("local").unwrap_or(variable);
                let variable = variable.trim();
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
    let body = body.trim().strip_prefix("0x").unwrap_or(body.trim());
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
