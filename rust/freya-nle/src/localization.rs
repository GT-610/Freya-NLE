//! UI language selection and shared effect metadata translations.

include!(concat!(env!("OUT_DIR"), "/effect_metadata_translations.rs"));

use freya_nle_app::settings::SettingsStore;
use freya_nle_app::status::StatusMessage;
use std::borrow::Cow;
use std::cell::Cell;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UiLanguage {
    English,
    SimplifiedChinese,
    Japanese,
}

impl UiLanguage {
    pub(super) fn slint_locale(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::SimplifiedChinese => "zh_CN",
            Self::Japanese => "ja_JP",
        }
    }
}

thread_local! {
    pub(super) static CURRENT_UI_LANGUAGE: Cell<UiLanguage> = const { Cell::new(UiLanguage::English) };
}

pub(super) fn localized(
    english: &'static str,
    simplified_chinese: &'static str,
    japanese: &'static str,
) -> &'static str {
    match current_ui_language() {
        UiLanguage::English => english,
        UiLanguage::SimplifiedChinese => simplified_chinese,
        UiLanguage::Japanese => japanese,
    }
}

/// Renders a status line the application layer composed in the interface's own
/// language, and falls back to the untranslated text for anything that layer could
/// not compose - a core error, a path, a file name.
pub(super) fn status_line(fallback: &str, message: Option<&StatusMessage>) -> slint::SharedString {
    let Some(message) = message else {
        return fallback.into();
    };
    match current_ui_language() {
        UiLanguage::English => message.english(),
        UiLanguage::SimplifiedChinese => message.simplified_chinese(),
        UiLanguage::Japanese => message.japanese(),
    }
    .into()
}

pub(super) fn current_ui_language() -> UiLanguage {
    CURRENT_UI_LANGUAGE.with(|language| language.get())
}

/// Renders one importer note in the interface language.
///
/// Import notes are composed in the UI-independent importer crate so that
/// reports, logs and tests share one vocabulary. The dialog translates the
/// known note shapes here, at the presentation boundary; effect names, script
/// names and identifiers stay verbatim. Anything unrecognised is returned
/// unchanged instead of being partly rewritten.
pub(super) fn localized_import_note(note: &str) -> String {
    localized_import_note_for(current_ui_language(), note)
}

/// Splits a display-name diagnostic at the `": "` that precedes a known
/// message template. Effect names come straight from `_name` and may contain
/// `": "` themselves, so the first separator is not necessarily the one
/// before the diagnostic.
fn split_display_diagnostic(note: &str) -> Option<(&str, &str)> {
    note.match_indices(": ").find_map(|(index, separator)| {
        let (display, message) = (&note[..index], &note[index + separator.len()..]);
        is_known_display_diagnostic(message).then_some((display, message))
    })
}

fn is_known_display_diagnostic(message: &str) -> bool {
    if matches!(
        message,
        "built-in ExEdit effect; not translated yet, kept as a disabled placeholder"
            | "built-in ExEdit object; not imported yet, its filters stay as disabled placeholders"
            | "no Freya NLE equivalent, preserved as a disabled placeholder"
            | "the GroupControl object has no usable layer range"
            | "波紋数/波紋間隔/増幅減衰回数 settings are not translated yet, preserved as a disabled placeholder"
    ) {
        return true;
    }
    if message
        .strip_prefix("needs the ExEdit script ")
        .and_then(|rest| rest.strip_suffix(", preserved as a disabled placeholder"))
        .is_some()
    {
        return true;
    }
    if message
        .strip_suffix(", preserved as a disabled placeholder")
        .and_then(|rest| rest.strip_prefix("ExEdit script "))
        .is_some_and(|rest| script_budget_reason(rest, false).is_some())
    {
        return true;
    }
    message.strip_prefix("the ").is_some_and(|rest| {
        rest.strip_suffix(" object is not available").is_some()
            || rest.strip_suffix(" effect is not available").is_some()
    })
}

/// Matches the importer's fixed script-budget reasons from the end of the
/// message so script names containing spaces stay intact, and returns the
/// localized reason. Japanese uses the attributive form before `ため`.
fn script_budget_reason(rest: &str, zh: bool) -> Option<(&str, String)> {
    if let Some(script) = rest.strip_suffix(" exceeds the aggregate script source budget") {
        return Some((
            script,
            if zh {
                "超出脚本源码总量上限".to_owned()
            } else {
                "スクリプト本文の合計上限を超えている".to_owned()
            },
        ));
    }
    let (script, limit) = rest
        .strip_suffix("-byte script body limit")
        .and_then(|prefix| prefix.rsplit_once(" exceeds the "))
        .filter(|(_, limit)| {
            !limit.is_empty() && limit.bytes().all(|byte| byte.is_ascii_digit())
        })?;
    Some((
        script,
        if zh {
            format!("超出 {limit} 字节的脚本正文上限")
        } else {
            format!("スクリプト本文の上限 {limit} バイトを超えている")
        },
    ))
}

fn localized_import_note_for(language: UiLanguage, note: &str) -> String {
    let english = UiLanguage::English == language;
    if english {
        return note.to_owned();
    }
    let zh = UiLanguage::SimplifiedChinese == language;
    let ja = UiLanguage::Japanese == language;
    debug_assert!(zh || ja);

    // Notes that begin with an AviUtl2 object or figure rather than a display name.
    if let Some(rest) = note.strip_prefix("object ")
        && let Some((object, message)) = rest.split_once(" at frame ")
        && let Some(frame) = message.strip_suffix(" has nothing importable")
    {
        return if zh {
            format!("对象 {object}（第 {frame} 帧）没有可导入的内容")
        } else {
            format!("オブジェクト {object}（{frame} フレーム）にインポートできる内容がありません")
        };
    }
    if let Some(rest) = note.strip_prefix("object ")
        && let Some((object, message)) = rest.split_once(": ")
    {
        if message == "the filter object has no filters" {
            return if zh {
                format!("对象 {object}：滤镜对象没有任何滤镜")
            } else {
                format!("オブジェクト {object}：フィルターオブジェクトにフィルターがありません")
            };
        }
        if message == "a transform on a group control is not imported" {
            return if zh {
                format!("对象 {object}：组控制上的变换不会导入")
            } else {
                format!("オブジェクト {object}：グループ制御の標準描画はインポートされません")
            };
        }
        if message == "映像再生 is imported as a video object; its audio stream is not imported"
        {
            return if zh {
                format!("对象 {object}：映像再生按视频对象导入，其中的音频流不会导入")
            } else {
                format!(
                    "オブジェクト {object}：映像再生は動画オブジェクトとしてインポートされ、音声ストリームはインポートされません"
                )
            };
        }
        if message == "深度ぼけ has no Freya NLE counterpart on the camera and is not imported"
        {
            return if zh {
                format!("对象 {object}：摄像机上没有与深度ぼけ对应的功能，因此不导入")
            } else {
                format!(
                    "オブジェクト {object}：Freya NLE のカメラに対応する深度ぼけがないため、インポートされません"
                )
            };
        }
        if let Some(name) = message
            .strip_prefix("filter ")
            .and_then(|name| name.strip_suffix(" has no Freya NLE mapping, kept as a placeholder"))
        {
            return if zh {
                format!("对象 {object}：滤镜 {name} 没有对应的 Freya NLE 映射，已保留为占位项")
            } else {
                format!(
                    "オブジェクト {object}：フィルター {name} に対応する Freya NLE のマッピングがないため、プレースホルダーとして保持しました"
                )
            };
        }
        if let Some(name) =
            message.strip_suffix(" has no Freya NLE filter mapping, kept as a placeholder")
        {
            return if zh {
                format!("对象 {object}：{name} 没有对应的 Freya NLE 滤镜映射，已保留为占位项")
            } else {
                format!(
                    "オブジェクト {object}：{name} に対応する Freya NLE のフィルターがないため、プレースホルダーとして保持しました"
                )
            };
        }
        if let Some(other) =
            message.strip_suffix(" is not an importable AviUtl2 object, kept as a placeholder")
        {
            return if zh {
                format!("对象 {object}：{other} 不是可导入的 AviUtl2 对象，已保留为占位项")
            } else {
                format!(
                    "オブジェクト {object}：{other} はインポートできる AviUtl2 オブジェクトではないため、プレースホルダーとして保持しました"
                )
            };
        }
    }
    if let Some(rest) = note.strip_prefix("object at frame ")
        && let Some(frame) = rest.strip_suffix(" has no filters")
    {
        return if zh {
            format!("第 {frame} 帧的对象没有滤镜")
        } else {
            format!("{frame} フレーム目のオブジェクトにフィルターがありません")
        };
    }
    if let Some(rest) = note.strip_prefix("figure ")
        && let Some(other) =
            rest.strip_suffix(" has no Freya NLE counterpart, kept as a placeholder")
    {
        return if zh {
            format!("图形 {other} 没有对应的 Freya NLE 对象，已保留为占位项")
        } else {
            format!(
                "図形 {other} に対応する Freya NLE のオブジェクトがないため、プレースホルダーとして保持しました"
            )
        };
    }
    if let Some(rest) = note.strip_prefix("text decoration ")
        && let Some(decoration) = rest.strip_suffix(" has no counterpart")
    {
        return if zh {
            format!("文字装饰 {decoration} 没有对应设置")
        } else {
            format!("文字装飾 {decoration} に対応する設定がありません")
        };
    }
    if let Some((display, message)) = split_display_diagnostic(note) {
        if message == "built-in ExEdit effect; not translated yet, kept as a disabled placeholder" {
            return if zh {
                format!("{display}：ExEdit 内置效果，尚未翻译，已保留为禁用占位项")
            } else {
                format!(
                    "{display}：ExEdit の組み込みエフェクトですが未対応のため、無効なプレースホルダーとして保持しました"
                )
            };
        }
        if message
            == "built-in ExEdit object; not imported yet, its filters stay as disabled placeholders"
        {
            return if zh {
                format!("{display}：ExEdit 内置对象，尚未导入，其滤镜保留为禁用占位项")
            } else {
                format!(
                    "{display}：ExEdit の組み込みオブジェクトですが未対応のため、フィルターは無効なプレースホルダーとして保持しました"
                )
            };
        }
        if message == "no Freya NLE equivalent, preserved as a disabled placeholder" {
            return if zh {
                format!("{display}：Freya NLE 没有对应功能，已保留为禁用占位项")
            } else {
                format!(
                    "{display}：Freya NLE に対応する機能がないため、無効なプレースホルダーとして保持しました"
                )
            };
        }
        if let Some(script) = message
            .strip_prefix("needs the ExEdit script ")
            .and_then(|rest| rest.strip_suffix(", preserved as a disabled placeholder"))
        {
            return if zh {
                format!("{display}：需要 ExEdit 脚本 {script}，已保留为禁用占位项")
            } else {
                format!(
                    "{display}：ExEdit スクリプト {script} が必要なため、無効なプレースホルダーとして保持しました"
                )
            };
        }
        if message == "the GroupControl object has no usable layer range" {
            return if zh {
                format!("{display}：GroupControl 对象没有可用的图层范围")
            } else {
                format!("{display}：GroupControl オブジェクトに使用できるレイヤー範囲がありません")
            };
        }
        if message
            == "波紋数/波紋間隔/増幅減衰回数 settings are not translated yet, preserved as a disabled placeholder"
        {
            return if zh {
                format!("{display}：波紋数/波紋間隔/増幅減衰回数 设置尚未翻译，已保留为禁用占位项")
            } else {
                format!(
                    "{display}：波紋数/波紋間隔/増幅減衰回数 の設定は未対応のため、無効なプレースホルダーとして保持しました"
                )
            };
        }
        if let Some(rest) = message
            .strip_suffix(", preserved as a disabled placeholder")
            .and_then(|rest| rest.strip_prefix("ExEdit script "))
            && let Some((script, reason)) = script_budget_reason(rest, zh)
        {
            return if zh {
                format!("{display}：ExEdit 脚本 {script} {reason}，已保留为禁用占位项")
            } else {
                format!(
                    "{display}：ExEdit スクリプト {script} は {reason}ため、無効なプレースホルダーとして保持しました"
                )
            };
        }
        if let Some(kind) = message.strip_prefix("the ").and_then(|rest| {
            rest.strip_suffix(" object is not available")
                .map(|id| (id, true))
                .or_else(|| {
                    rest.strip_suffix(" effect is not available")
                        .map(|id| (id, false))
                })
        }) {
            let (id, object) = kind;
            return match (zh, object) {
                (true, true) => format!("{display}：没有可用的 {id} 对象"),
                (true, false) => format!("{display}：没有可用的 {id} 效果"),
                (false, true) => format!("{display}：{id} オブジェクトを利用できません"),
                (false, false) => format!("{display}：{id} エフェクトを利用できません"),
            };
        }
    }
    note.to_owned()
}

pub(super) fn localized_effect_metadata(value: &str) -> Cow<'_, str> {
    let translated = |catalog: &'static [(&'static str, &'static str)]| {
        catalog
            .binary_search_by_key(&value, |(source, _)| *source)
            .ok()
            .map(|index| catalog[index].1)
    };
    match current_ui_language() {
        UiLanguage::English => translated(EFFECT_METADATA_ENGLISH)
            .map(Cow::Borrowed)
            .unwrap_or_else(|| Cow::Borrowed(value)),
        UiLanguage::SimplifiedChinese => translated(EFFECT_METADATA_SIMPLIFIED_CHINESE)
            .or_else(|| translated(EFFECT_METADATA_ENGLISH))
            .map(Cow::Borrowed)
            .unwrap_or_else(|| Cow::Borrowed(value)),
        UiLanguage::Japanese => Cow::Borrowed(value),
    }
}

pub(super) fn localized_effect_categories(categories: &[String]) -> String {
    categories
        .iter()
        .map(|category| localized_effect_metadata(category).into_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Selects a persisted language or follows the operating-system locale.
/// English is the source language and therefore also the fallback for an
/// unsupported or unavailable locale.
pub(super) fn select_bundled_ui_translation(
    settings: &SettingsStore,
) -> Result<UiLanguage, String> {
    let language = configured_ui_language(settings);
    slint::select_bundled_translation(language.slint_locale())
        .map_err(|error| error.to_string())?;
    CURRENT_UI_LANGUAGE.with(|current| current.set(language));
    Ok(language)
}

fn configured_ui_language(settings: &SettingsStore) -> UiLanguage {
    match settings
        .value("uiLanguage")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("System")
    {
        "SimplifiedChinese" => UiLanguage::SimplifiedChinese,
        "Japanese" => UiLanguage::Japanese,
        "English" => UiLanguage::English,
        _ => system_ui_language(),
    }
}

fn system_ui_language() -> UiLanguage {
    let locale = sys_locale::get_locale()
        .or_else(|| {
            std::env::var("LC_ALL")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            std::env::var("LC_MESSAGES")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .or_else(|| std::env::var("LANG").ok().filter(|value| !value.is_empty()))
        .unwrap_or_default();
    ui_language_from_locale(&locale)
}

pub(super) fn ui_language_from_locale(locale: &str) -> UiLanguage {
    let locale = locale.trim().to_ascii_lowercase();
    if locale.starts_with("zh") {
        UiLanguage::SimplifiedChinese
    } else if locale.starts_with("ja") {
        UiLanguage::Japanese
    } else {
        UiLanguage::English
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `@tr` message in the Slint sources must have a non-empty entry in
    /// both bundled catalogs. Slint falls back to the English source for a
    /// missing message, so an omission otherwise only shows up as a stray
    /// English label in a translated window (as "Batch Output" did).
    #[test]
    fn every_slint_string_is_present_in_the_bundled_catalogs() {
        use std::collections::{BTreeSet, HashMap};

        fn unescape(inner: &str) -> String {
            let mut out = String::with_capacity(inner.len());
            let mut chars = inner.chars();
            while let Some(ch) = chars.next() {
                if ch != '\\' {
                    out.push(ch);
                    continue;
                }
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            }
            out
        }

        // PO catalog split by context: `None` is the plain catalog, `Some(ctx)`
        // holds entries selected by `@tr("ctx" => "source")`.
        type Catalog = HashMap<Option<String>, HashMap<String, String>>;

        fn read_po(path: &std::path::Path) -> Catalog {
            let text = std::fs::read_to_string(path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
            let mut catalog: Catalog = HashMap::new();
            let mut context: Option<String> = None;
            let mut msgid: Option<String> = None;
            let mut msgstr: Option<String> = None;
            let flush = |catalog: &mut Catalog,
                         context: &Option<String>,
                         msgid: &mut Option<String>,
                         msgstr: &mut Option<String>| {
                if let (Some(id), Some(value)) = (msgid.take(), msgstr.take()) {
                    catalog
                        .entry(context.clone())
                        .or_default()
                        .insert(id, value);
                } else {
                    *msgid = None;
                    *msgstr = None;
                }
            };
            for line in text.lines() {
                if let Some(value) = line.strip_prefix("msgctxt ") {
                    flush(&mut catalog, &context, &mut msgid, &mut msgstr);
                    context = Some(unescape(&po_string(value)));
                } else if let Some(value) = line.strip_prefix("msgid ") {
                    if msgstr.is_some() {
                        flush(&mut catalog, &context, &mut msgid, &mut msgstr);
                    }
                    msgid = Some(unescape(&po_string(value)));
                } else if let Some(value) = line.strip_prefix("msgstr ") {
                    msgstr = Some(unescape(&po_string(value)));
                } else if line.starts_with('"') {
                    let value = unescape(&po_string(line));
                    if let Some(translation) = msgstr.as_mut() {
                        translation.push_str(&value);
                    } else if let Some(id) = msgid.as_mut() {
                        id.push_str(&value);
                    }
                } else if line.trim().is_empty() {
                    flush(&mut catalog, &context, &mut msgid, &mut msgstr);
                    context = None;
                }
            }
            flush(&mut catalog, &context, &mut msgid, &mut msgstr);
            catalog
        }

        fn po_string(value: &str) -> String {
            let trimmed = value.trim();
            trimmed
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .unwrap_or(trimmed)
                .to_owned()
        }

        fn read_slint_string(after: &str) -> Option<(String, &str)> {
            let mut escaped = false;
            for (index, ch) in after.char_indices() {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    return Some((unescape(&after[..index]), &after[index + 1..]));
                }
            }
            None
        }

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut plain = BTreeSet::new();
        let mut contextual = BTreeSet::new();
        for entry in std::fs::read_dir(root.join("ui")).expect("read ui folder") {
            let path = entry.expect("ui entry").path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("slint") {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("read slint source");
            let mut rest = source.as_str();
            while let Some(start) = rest.find("@tr(") {
                let after = rest[start + 4..].trim_start();
                let Some((first, tail)) = after.strip_prefix('"').and_then(read_slint_string)
                else {
                    break;
                };
                let tail = tail.trim_start();
                if let Some(after_arrow) = tail.strip_prefix("=>") {
                    let Some((source, tail)) = after_arrow
                        .trim_start()
                        .strip_prefix('"')
                        .and_then(read_slint_string)
                    else {
                        break;
                    };
                    contextual.insert((first, source));
                    rest = tail;
                } else {
                    plain.insert(first);
                    rest = tail;
                }
            }
        }
        assert!(plain.len() > 500, "unexpectedly few Slint strings");
        assert!(
            contextual.len() >= 8,
            "contextual Slint strings were not found"
        );
        for locale in ["zh_CN", "ja_JP"] {
            let catalog = read_po(
                &root
                    .join("translations")
                    .join(locale)
                    .join("LC_MESSAGES")
                    .join("freya-nle.po"),
            );
            let plain_catalog = catalog.get(&None);
            let missing_plain = plain
                .iter()
                .filter(|source| {
                    plain_catalog
                        .and_then(|entries| entries.get(source.as_str()))
                        .is_none_or(String::is_empty)
                })
                .collect::<Vec<_>>();
            assert!(
                missing_plain.is_empty(),
                "{locale} is missing translations for {missing_plain:?}"
            );
            let mut missing_context = Vec::new();
            for (context, source) in &contextual {
                let translated = catalog
                    .get(&Some(context.clone()))
                    .and_then(|entries| entries.get(source))
                    .is_some_and(|value| !value.is_empty());
                if !translated {
                    missing_context.push((context, source));
                }
            }
            assert!(
                missing_context.is_empty(),
                "{locale} is missing contextual translations for {missing_context:?}"
            );
        }
    }

    #[test]
    fn import_notes_are_presented_in_the_selected_language() {
        let classic =
            "ワイプ: built-in ExEdit effect; not translated yet, kept as a disabled placeholder";
        let aup2 = "object 6: クロマキー has no Freya NLE filter mapping, kept as a placeholder";
        let figure = "figure \"三角形\" has no Freya NLE counterpart, kept as a placeholder";
        for note in [classic, aup2, figure] {
            assert_eq!(localized_import_note_for(UiLanguage::English, note), note);
        }
        for (language, expected) in [
            (UiLanguage::SimplifiedChinese, "尚未翻译"),
            (UiLanguage::Japanese, "未対応"),
        ] {
            let translated = localized_import_note_for(language, classic);
            assert!(translated.contains("ワイプ"), "{translated}");
            assert!(translated.contains(expected), "{translated}");
            assert!(!translated.contains("placeholder"), "{translated}");

            let translated = localized_import_note_for(language, aup2);
            assert!(translated.contains("クロマキー"), "{translated}");
            assert!(translated.contains("Freya NLE"), "{translated}");
            assert!(
                !translated.contains("kept as a placeholder"),
                "{translated}"
            );

            let translated = localized_import_note_for(language, figure);
            assert!(translated.contains("三角形"), "{translated}");
            assert!(!translated.contains("counterpart"), "{translated}");
        }
        assert!(localized_import_note_for(UiLanguage::SimplifiedChinese, classic).contains("占位"));
        assert!(localized_import_note_for(UiLanguage::Japanese, aup2).contains("プレースホルダー"));
        // Unknown diagnostics stay intact rather than being partially rewritten.
        let unknown = "custom error: something the presenter does not know";
        assert_eq!(
            localized_import_note_for(UiLanguage::SimplifiedChinese, unknown),
            unknown
        );
    }

    #[test]
    fn structured_import_notes_keep_their_names_and_identifiers() {
        let note = "text: needs the ExEdit script my_effect, preserved as a disabled placeholder";
        let zh = localized_import_note_for(UiLanguage::SimplifiedChinese, note);
        assert_eq!(zh, "text：需要 ExEdit 脚本 my_effect，已保留为禁用占位项");
        let note = "object 12: filter ワイプ has no Freya NLE mapping, kept as a placeholder";
        let ja = localized_import_note_for(UiLanguage::Japanese, note);
        assert!(ja.starts_with("オブジェクト 12："));
        assert!(ja.contains("フィルター ワイプ"));
        let note =
            "object 7: 映像再生 is imported as a video object; its audio stream is not imported";
        let zh = localized_import_note_for(UiLanguage::SimplifiedChinese, note);
        assert!(zh.contains("对象 7："));
        assert!(zh.contains("音频流不会导入"));
    }

    #[test]
    fn script_budget_notes_keep_spaced_script_names() {
        let budget = "アニメーション効果: ExEdit script my effect exceeds the aggregate script source budget, preserved as a disabled placeholder";
        let zh = localized_import_note_for(UiLanguage::SimplifiedChinese, budget);
        assert_eq!(
            zh,
            "アニメーション効果：ExEdit 脚本 my effect 超出脚本源码总量上限，已保留为禁用占位项"
        );
        let ja = localized_import_note_for(UiLanguage::Japanese, budget);
        assert_eq!(
            ja,
            "アニメーション効果：ExEdit スクリプト my effect は スクリプト本文の合計上限を超えているため、無効なプレースホルダーとして保持しました"
        );

        let body_limit = "filter: ExEdit script long script name exceeds the 65536-byte script body limit, preserved as a disabled placeholder";
        let zh = localized_import_note_for(UiLanguage::SimplifiedChinese, body_limit);
        assert_eq!(
            zh,
            "filter：ExEdit 脚本 long script name 超出 65536 字节的脚本正文上限，已保留为禁用占位项"
        );
        let ja = localized_import_note_for(UiLanguage::Japanese, body_limit);
        assert!(ja.contains("ExEdit スクリプト long script name は"), "{ja}");
        assert!(ja.contains("65536 バイトを超えているため"), "{ja}");

        // An unrecognised reason is left alone rather than partly rewritten.
        let unknown = "filter: ExEdit script my effect failed for another reason, preserved as a disabled placeholder";
        assert_eq!(
            localized_import_note_for(UiLanguage::SimplifiedChinese, unknown),
            unknown
        );
    }

    #[test]
    fn display_names_with_colons_keep_known_diagnostics_translatable() {
        for (display, note) in [
            (
                "custom effect",
                "custom effect: needs the ExEdit script my_effect, preserved as a disabled placeholder",
            ),
            (
                "custom: effect",
                "custom: effect: needs the ExEdit script my_effect, preserved as a disabled placeholder",
            ),
        ] {
            let zh = localized_import_note_for(UiLanguage::SimplifiedChinese, note);
            assert_eq!(
                zh,
                format!("{display}：需要 ExEdit 脚本 my_effect，已保留为禁用占位项")
            );
            let ja = localized_import_note_for(UiLanguage::Japanese, note);
            assert_eq!(
                ja,
                format!(
                    "{display}：ExEdit スクリプト my_effect が必要なため、無効なプレースホルダーとして保持しました"
                )
            );
        }
    }
}
