//! Cross-checks the `.aup` reader against an independent implementation.
//!
//! AupDotNet (MIT, <https://github.com/karoterra/AupDotNet>) ships the test projects it
//! validates its own reader with, together with the expected object tables and the
//! object files it exports for each scene. Comparing against those catches mistakes a
//! self-written fixture cannot: a checkbox that is really a dialog button, a colour
//! stored as BGR, a script id that is two shorts, or a chained section that inherits its
//! effect state from the first section.
//!
//! The data is not part of this repository. Point `AUP_REFERENCE` at AupDotNet's
//! `testdata/Exedit` directory and run:
//!
//! ```sh
//! AUP_REFERENCE=/path/to/AupDotNet/testdata/Exedit \
//!     cargo test -p freya-nle-app --test aup_reference -- --ignored --nocapture
//! ```

use freya_nle_core::exo::{ExoFile, parse_project};
use serde_json::Value;
use std::path::{Path, PathBuf};

fn projects(root: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = std::fs::read_dir(root)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|extension| extension == "aup"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

fn reference_root() -> PathBuf {
    PathBuf::from(
        std::env::var("AUP_REFERENCE")
            .expect("set AUP_REFERENCE to AupDotNet's testdata/Exedit directory"),
    )
}

#[test]
#[ignore = "needs AupDotNet's test data; set AUP_REFERENCE"]
fn object_records_match_the_reference_reader() {
    let root = reference_root();
    let mut problems = Vec::new();
    let mut compared = 0usize;
    for path in projects(&root) {
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let Ok(expected) =
            std::fs::read_to_string(path.with_file_name(format!("{stem}_TimelineObject.json")))
        else {
            continue;
        };
        let expected: Vec<Value> = serde_json::from_str(&expected).expect("reference json");
        let bytes = std::fs::read(&path).expect("read project");
        let project =
            parse_project(&bytes).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        if project.objects.len() != expected.len() {
            problems.push(format!(
                "{stem}: {} objects, reference {}",
                project.objects.len(),
                expected.len()
            ));
            continue;
        }
        for (index, (object, want)) in project.objects.iter().zip(&expected).enumerate() {
            compared += 1;
            let number = |key: &str| want.get(key).and_then(Value::as_u64).unwrap_or(0);
            let flag = |key: &str| want.get(key).and_then(Value::as_bool).unwrap_or(false);
            let mut mismatched = Vec::new();
            if u64::from(object.flags) != number("Flag") {
                mismatched.push("Flag");
            }
            if u64::from(object.start) != number("StartFrame") {
                mismatched.push("StartFrame");
            }
            if u64::from(object.end) != number("EndFrame") {
                mismatched.push("EndFrame");
            }
            if u64::from(object.chain_group) != number("ChainGroup") {
                mismatched.push("ChainGroup");
            }
            if object.chain != flag("Chain") {
                mismatched.push("Chain");
            }
            if u64::from(object.group) != number("Group") {
                mismatched.push("Group");
            }
            if u64::from(object.layer) != number("LayerIndex") {
                mismatched.push("LayerIndex");
            }
            if u64::from(object.scene) != number("SceneIndex") {
                mismatched.push("SceneIndex");
            }
            if object.filters.len() as u64 != number("EffectCount") {
                mismatched.push("EffectCount");
            }
            if !mismatched.is_empty() {
                problems.push(format!("{stem}: object {index} differs in {mismatched:?}"));
            }
        }
    }
    assert!(compared > 0, "no reference object tables found");
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    eprintln!("{compared} object(s) match the reference");
}

#[test]
#[ignore = "needs AupDotNet's test data; set AUP_REFERENCE"]
fn converted_scenes_match_the_reference_exports() {
    let root = reference_root();
    let mut problems = Vec::new();
    let mut compared = 0usize;
    for path in projects(&root) {
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let bytes = std::fs::read(&path).expect("read project");
        let project =
            parse_project(&bytes).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        for (position, scene) in project.scenes().iter().enumerate() {
            let Ok(reference_bytes) =
                std::fs::read(path.with_file_name(format!("{stem}_{position}.exo")))
            else {
                continue;
            };
            let Ok(reference) = ExoFile::parse(&reference_bytes) else {
                problems.push(format!(
                    "{stem}/{position}: reference object file unreadable"
                ));
                continue;
            };
            compared += 1;
            let ours = match project.to_exo_file(scene.index) {
                Ok(ours) => ours,
                Err(error) => {
                    problems.push(format!("{stem}/{position}: conversion failed: {error}"));
                    continue;
                }
            };
            if ours.objects.len() != reference.objects.len() {
                problems.push(format!(
                    "{stem}/{position}: {} objects, reference {}",
                    ours.objects.len(),
                    reference.objects.len()
                ));
                continue;
            }
            for (index, (object, want)) in ours.objects.iter().zip(&reference.objects).enumerate() {
                if object.start != want.start
                    || object.end != want.end
                    || object.layer != want.layer
                    || object.chain != want.chain
                    || object.overlay != want.overlay
                {
                    problems.push(format!(
                        "{stem}/{position}: object {index} placement differs"
                    ));
                }
                if object.filters.len() != want.filters.len() {
                    problems.push(format!(
                        "{stem}/{position}: object {index} filter count differs"
                    ));
                    continue;
                }
                for (slot, (filter, reference_filter)) in
                    object.filters.iter().zip(&want.filters).enumerate()
                {
                    let where_ = format!("{stem}/{position}: object {index} slot {slot}");
                    if filter.display_name() != reference_filter.display_name() {
                        problems.push(format!(
                            "{where_}: {:?} != {:?}",
                            filter.display_name(),
                            reference_filter.display_name()
                        ));
                        continue;
                    }
                    for (key, value) in &filter.entries {
                        // The reference writes a media path as `file=`, while the project
                        // reader keeps the original payload as `_exdata`; both carry the
                        // same path and neither form is comparable here.
                        if matches!(key.as_str(), "_exdata" | "file" | "text") {
                            continue;
                        }
                        match reference_filter.value(key) {
                            Some(other) if other == value => {}
                            Some(other) => {
                                problems.push(format!("{where_}: {key}={value:?} != {other:?}"))
                            }
                            None if key == "param"
                                || object.chain && matches!(key.as_str(), "type" | "filter") => {}
                            None => problems.push(format!("{where_}: extra {key}={value:?}")),
                        }
                    }
                    // A missing entry is a regression too: checking only what we emitted
                    // lets a stopped trackbar pass unnoticed. Reference exports also carry
                    // effect-specific internals this reader intentionally keeps raw, so the
                    // check covers the fields every translated effect is expected to carry.
                    const CHECKED: &[&str] = &[
                        "X",
                        "Y",
                        "Z",
                        "中心X",
                        "中心Y",
                        "中心Z",
                        "X軸回転",
                        "Y軸回転",
                        "Z軸回転",
                        "拡大率",
                        "縦横比",
                        "透明度",
                        "サイズ",
                        "ぼかし",
                        "色",
                        "text",
                    ];
                    if filter
                        .entries
                        .iter()
                        .any(|(key, _)| CHECKED.contains(&key.as_str()))
                    {
                        for (key, value) in &reference_filter.entries {
                            if CHECKED.contains(&key.as_str()) && filter.value(key).is_none() {
                                problems.push(format!("{where_}: missing {key}={value:?}"));
                            }
                        }
                    }
                    let text = |filter: &freya_nle_core::exo::ExoFilter| {
                        filter.utf16_text("text").unwrap_or_default()
                    };
                    if filter.display_name() == "テキスト" && text(filter) != text(reference_filter)
                    {
                        problems.push(format!("{where_}: text differs"));
                    }
                }
            }
        }
    }
    assert!(compared > 0, "no reference object files found");
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    eprintln!("{compared} scene(s) match the reference exports");
}

#[test]
#[ignore = "needs AupDotNet's test data; set AUP_REFERENCE"]
fn scenes_layers_and_motion_scripts_match_the_reference() {
    let root = reference_root();
    let mut problems = Vec::new();
    let mut compared = 0usize;
    for path in projects(&root) {
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let bytes = std::fs::read(&path).expect("read project");
        let project =
            parse_project(&bytes).unwrap_or_else(|error| panic!("{}: {error}", path.display()));

        if let Ok(json) = std::fs::read_to_string(path.with_file_name(format!("{stem}_scene.json")))
            && let Ok(expected) = serde_json::from_str::<Vec<Value>>(&json)
        {
            if expected.len() != project.scenes.len() {
                problems.push(format!("{stem}: scene count differs"));
            }
            for (index, (scene, want)) in project.scenes.iter().zip(&expected).enumerate() {
                let number = |key: &str| want.get(key).and_then(Value::as_u64).unwrap_or(u64::MAX);
                if u64::from(scene.index) != number("SceneIndex")
                    || scene.name != want.get("Name").and_then(Value::as_str).unwrap_or_default()
                    || u64::from(scene.width) != number("Width")
                    || u64::from(scene.height) != number("Height")
                    || u64::from(scene.length) != number("MaxFrame")
                {
                    problems.push(format!("{stem}: scene {index} differs"));
                }
                compared += 1;
            }
        }

        if let Ok(json) = std::fs::read_to_string(path.with_file_name(format!("{stem}_layer.json")))
            && let Ok(expected) = serde_json::from_str::<Vec<Value>>(&json)
        {
            if expected.len() != project.layers.len() {
                problems.push(format!("{stem}: layer count differs"));
            }
            for (index, (layer, want)) in project.layers.iter().zip(&expected).enumerate() {
                let number = |key: &str| want.get(key).and_then(Value::as_u64).unwrap_or(u64::MAX);
                let flags = number("Flag");
                if u64::from(layer.scene) != number("SceneIndex")
                    || u64::from(layer.index) != number("LayerIndex")
                    || layer.name != want.get("Name").and_then(Value::as_str).unwrap_or_default()
                    || layer.hidden != (flags & 1 != 0)
                    || layer.locked != (flags & 2 != 0)
                {
                    problems.push(format!("{stem}: layer {index} differs"));
                }
                compared += 1;
            }
        }

        if let Ok(json) =
            std::fs::read_to_string(path.with_file_name(format!("{stem}_trackbarScript.json")))
            && let Ok(expected) = serde_json::from_str::<Vec<Value>>(&json)
        {
            let names: Vec<&str> = expected
                .iter()
                .map(|entry| {
                    entry
                        .get("Name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                })
                .collect();
            if names
                != project
                    .motion_scripts
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
            {
                problems.push(format!("{stem}: motion scripts differ"));
            }
            compared += 1;
        }
    }
    assert!(
        compared > 0,
        "no reference scene, layer or script tables found"
    );
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    eprintln!("{compared} scene/layer/script table(s) match the reference");
}
