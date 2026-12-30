//! Catalog metadata must not fall back to Japanese in the English or Chinese UI.

use serde_json::Value;
use std::path::Path;

fn collect_strings(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for value in map.values() {
                collect_strings(value, found);
            }
        }
        Value::Array(items) => {
            for value in items {
                collect_strings(value, found);
            }
        }
        Value::String(text)
            if text.chars().any(|character| {
                ('\u{3040}'..='\u{30ff}').contains(&character)
                    || ('\u{4e00}'..='\u{9fff}').contains(&character)
            }) =>
        {
            found.push(text.clone());
        }
        _ => {}
    }
}

#[test]
fn every_japanese_catalog_string_has_english_and_chinese_translations() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let translations: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("i18n/effect-metadata.json")).unwrap(),
    )
    .unwrap();
    let english = translations["en_US"].as_object().unwrap();
    let chinese = translations["zh_CN"].as_object().unwrap();
    let mut strings = Vec::new();
    for directory in ["catalog/effects", "catalog/objects"] {
        for entry in std::fs::read_dir(root.join(directory)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let value: Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            collect_strings(&value, &mut strings);
        }
    }
    strings.sort();
    strings.dedup();
    let missing = strings
        .into_iter()
        .filter(|source| !english.contains_key(source) || !chinese.contains_key(source))
        .collect::<Vec<_>>();
    assert!(
        missing.is_empty(),
        "missing metadata translations: {missing:?}"
    );
}
