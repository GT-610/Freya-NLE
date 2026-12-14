//! Import check against a real AviUtl installation.
//!
//! Synthetic fixtures cover the code paths an object file can take, but only real files
//! exercise the combinations AviUtl actually writes: the object types mixed together, the
//! filter stacks, the code pages, the parameter spellings. This test imports every shipped
//! `.exo` and checks that nothing was silently lost on the way in.
//!
//! It is ignored by default because it needs an AviUtl package that is not part of the
//! repository. Point `AVIUTL_SAMPLES` at the package root (the directory holding
//! `exedit.auf`) and run:
//!
//! ```sh
//! AVIUTL_SAMPLES=/path/to/AviUtl cargo test -p freya-nle-app --test exo_samples \
//!     shipped_object_files_import_without_losing_objects -- --ignored --exact
//! ```
//!
//! Run the script registration check separately against a package with scripts. The
//! formula check requires the extended `uf_easing` scripts from the AviUtl CN pack.

use freya_nle_app::effect_catalog::EffectCatalog;
use freya_nle_app::exo_import::{
    ImportPlacement, PLACEHOLDER_ID, compose_dialog, plan_import_with_scripts,
};
use freya_nle_app::script_catalog::ScriptCatalog;
use freya_nle_core::api::{ProjectDocument, ProjectSettings, SceneDocument};
use freya_nle_core::exo::{ExoFile, ExoFilter, ExoObject, ScriptFile, ScriptFormat};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Collects every `.exo` file below `root`.
fn object_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exo"))
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn scene_for(file: &ExoFile) -> SceneDocument {
    SceneDocument {
        id: 1,
        name: "Root".to_owned(),
        label: String::new(),
        width: file.header.width,
        height: file.header.height,
        fps: file.header.fps(),
        start: 0,
        duration: file.header.length.max(1),
        nested_duration: 0,
        locked_layers: Vec::new(),
        hidden_layers: Vec::new(),
        grid_mode: "none".to_owned(),
        grid_bpm: 120.0,
        grid_offset: 0.0,
        grid_interval: 10,
        grid_subdivision: 4,
        enable_snap: true,
        magnetic_snap_range: 10,
        marks: Vec::new(),
        layer_settings: Vec::new(),
        extra: Default::default(),
    }
}

fn empty_project(file: &ExoFile, scene: &SceneDocument) -> ProjectDocument {
    ProjectDocument {
        version: 3,
        settings: ProjectSettings {
            width: file.header.width,
            height: file.header.height,
            fps: file.header.fps(),
            sample_rate: file.header.audio_rate,
            extra: Default::default(),
        },
        scenes: vec![scene.clone()],
        clips: Vec::new(),
        extra: Default::default(),
    }
}

/// What went wrong for one file, or nothing when the import held up.
fn check_import(
    file: &ExoFile,
    catalog: &EffectCatalog,
    scripts: Option<&ScriptCatalog>,
) -> Vec<String> {
    let mut problems = Vec::new();
    let scene = scene_for(file);
    // An empty scene means the import has nothing to collide with, so every object keeps the
    // placement the file gave it and the two lists line up one to one.
    let outcome = plan_import_with_scripts(
        file,
        &scene,
        &empty_project(file, &scene),
        catalog,
        scripts,
        1,
        ImportPlacement::default(),
    );

    let expected = file
        .objects
        .iter()
        .filter(|object| object.object_filter().is_some())
        .collect::<Vec<&ExoObject>>();
    if expected.len() != outcome.clips.len() {
        problems.push(format!(
            "{} object(s) with a body became {} clip(s)",
            expected.len(),
            outcome.clips.len()
        ));
    }
    if outcome.report.objects != outcome.clips.len() {
        problems.push(format!(
            "the report counted {} object(s) for {} clip(s)",
            outcome.report.objects,
            outcome.clips.len()
        ));
    }
    if outcome.report.translated + outcome.report.scripts + outcome.report.placeholders == 0
        && !outcome.clips.is_empty()
    {
        problems.push("the import reported nothing about what it did".to_owned());
    }

    let mut missing_descriptions = 0;
    for (index, (object, clip)) in expected.iter().zip(&outcome.clips).enumerate() {
        // ExEdit frames and layers are 1-based on disk.
        let expected_start = object.start.saturating_sub(1);
        let expected_layer = object.layer.saturating_sub(1);
        if clip.start != expected_start {
            problems.push(format!(
                "[{index}] start {expected_start} -> {}",
                clip.start
            ));
        }
        if clip.duration != object.duration().max(1) {
            problems.push(format!(
                "[{index}] duration {} -> {}",
                object.duration().max(1),
                clip.duration
            ));
        }
        if clip.layer != expected_layer {
            problems.push(format!(
                "[{index}] layer {expected_layer} -> {}",
                clip.layer
            ));
        }
        if clip.clip_type.is_empty() {
            problems.push(format!("[{index}] the clip has no type"));
        }
        if clip.clip_by_upper_object != object.overlay {
            problems.push(format!("[{index}] overlay flag changed"));
        }
        if clip.effects.is_empty() {
            problems.push(format!("[{index}] the clip has no effects"));
        }
        // Every preserved entry keeps enough to be recognised: its name, and its script when
        // it had one. That is the promise that makes a partial translation acceptable.
        for effect in &clip.effects {
            if effect.id != PLACEHOLDER_ID {
                continue;
            }
            let named = effect
                .params
                .get("exoDisplayName")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty());
            if !named {
                problems.push(format!("[{index}] a placeholder lost its name"));
            }
            if effect.enabled {
                problems.push(format!("[{index}] a placeholder is enabled"));
            }
            // A resolved entry with parameters should carry its description unless the
            // importer explicitly reported omitting it to stay within the budget.
            if let Some(scripts) = scripts
                && let Some(name) = effect.params.get("exoScript").and_then(Value::as_str)
                && let Some(display) = effect.params.get("exoDisplayName").and_then(Value::as_str)
                && let Some(entry) = scripts.resolve_filter(&ExoFilter::new([
                    ("_name".to_owned(), display.to_owned()),
                    ("name".to_owned(), name.to_owned()),
                ]))
                && entry.has_parameters()
                && !effect.params.contains_key("exoScriptParams")
            {
                missing_descriptions += 1;
            }
        }
    }
    if missing_descriptions != outcome.report.script_descriptions_omitted {
        problems.push(format!(
            "{missing_descriptions} resolved placeholder(s) lacked descriptions; the import reported omitting {}",
            outcome.report.script_descriptions_omitted
        ));
    }
    problems
}

#[test]
#[ignore = "needs an AviUtl package; set AVIUTL_SAMPLES to its root"]
fn shipped_object_files_import_without_losing_objects() {
    let root = std::env::var("AVIUTL_SAMPLES")
        .map(PathBuf::from)
        .expect("set AVIUTL_SAMPLES to the AviUtl package root");
    let files = object_files(&root);
    assert!(!files.is_empty(), "no .exo files under {}", root.display());

    let (catalog, _) = EffectCatalog::load();
    let scripts = ScriptCatalog::scan(&root);
    let mut failures = Vec::new();
    let mut total = 0;
    for path in &files {
        let bytes = std::fs::read(path).expect("object file is readable");
        let file = ExoFile::parse(&bytes).expect("object file parses");
        total += file.objects.len();
        for problem in check_import(&file, &catalog, Some(&scripts)) {
            failures.push(format!("{}: {problem}", path.display()));
        }
    }
    assert!(
        failures.is_empty(),
        "{} problem(s) across {} file(s), {} object(s):\n{}",
        failures.len(),
        files.len(),
        total,
        failures.join("\n")
    );
}

/// The corpus check evaluates with the entry's declared defaults, exactly what the
/// import folds in when an object file stored no dialog values.
fn compose_dialog_defaults(entry: &freya_nle_core::exo::ScriptEntry) -> Option<String> {
    let filter = ExoFilter::new([("_name".to_owned(), "カスタムオブジェクト".to_owned())]);
    compose_dialog(entry, &filter)
}

/// Smoke-check known registrations in the two local reference packages.
#[test]
#[ignore = "needs an AviUtl package; set AVIUTL_SAMPLES to its root"]
fn script_files_parse_and_register_their_entries() {
    let root = std::env::var("AVIUTL_SAMPLES")
        .map(PathBuf::from)
        .expect("set AVIUTL_SAMPLES to the AviUtl package root");
    let catalog = ScriptCatalog::scan(&root);
    assert!(
        catalog.file_count() > 0,
        "no script files under {}",
        root.display()
    );
    if root.join("script.anm2").is_file() {
        let entry = catalog
            .resolve("震える@script")
            .expect("a real ExEdit2 entry");
        assert_eq!(entry.tracks[0].label, "振幅");
        assert_eq!(entry.tracks[0].default, 5.0);
    }
    if root.join("script/[Undofish]/uf_easing.obj").is_file() {
        let object = ExoFilter::new([
            ("_name".into(), "自定义物件".into()),
            ("name".into(), "uf_easing".into()),
        ]);
        let entry = catalog
            .resolve_filter(&object)
            .expect("the actual custom object, not the same-stem animation");
        assert_eq!(entry.tracks[1].label, "XYZ");
    }
}

/// The real Lua exponential formula differs from the native interpolation with the same name.
#[test]
#[ignore = "needs the AviUtl_CN package with the extended uf_easing modules"]
fn uf_easing_exponential_uses_the_package_module_formula() {
    let root = std::env::var("AVIUTL_SAMPLES")
        .map(PathBuf::from)
        .expect("set AVIUTL_SAMPLES to the AviUtl_CN package root");
    assert!(root.join("script/[Undofish]/@uf_easing.tra").is_file());
    let scripts = ScriptCatalog::scan(&root);
    let input = "[exedit]\nrate=20\nscale=1\n[0]\nstart=1\nend=4\nlayer=1\n[0.0]\n_name=図形\n[0.1]\n_name=標準描画\nX=0,100,15@easing_普通@uf_easing,22\n";
    let file = ExoFile::parse(input.as_bytes()).unwrap();
    let scene = scene_for(&file);
    let (catalog, _) = EffectCatalog::load();
    let outcome = plan_import_with_scripts(
        &file,
        &scene,
        &empty_project(&file, &scene),
        &catalog,
        Some(&scripts),
        1,
        ImportPlacement::default(),
    );
    let effect = &outcome.clips[0].effects[0];
    let track = &effect.keyframes.as_ref().unwrap()["x"];
    let value =
        freya_nle_core::api::evaluate_keyframe_track(Some(track), &effect.params["x"], 4, 2);
    let expected = 100.0 * 2.0_f64.powi(-5) - 0.1;
    assert!(
        (value.as_f64().unwrap() - expected).abs() < 1e-9,
        "{value}: {:?}",
        outcome.report.notes
    );
    assert_eq!(track["points"][2]["options"]["exoMotionEvaluated"], true);
}

#[test]
#[ignore = "needs an AviUtl package; set AVIUTL_SAMPLES to its root"]
fn custom_object_scripts_evaluate_with_neutral_parameters() {
    let root =
        std::env::var("AVIUTL_SAMPLES").expect("set AVIUTL_SAMPLES to the AviUtl package root");
    let root = Path::new(&root);
    let catalog = ScriptCatalog::scan(root);

    let mut entries = 0usize;
    let mut evaluated = 0usize;
    let mut animation_entries = 0usize;
    let mut animation_mutations = 0usize;
    let mut unsupported: BTreeMap<String, usize> = BTreeMap::new();
    let mut runtime_errors = 0usize;
    let mut runtime_samples: Vec<(String, String)> = Vec::new();
    let mut no_draws = 0usize;
    let budget = freya_nle_core::exo::ScriptDrawBudget::new(4_000_000);
    // Classic custom-object and animation scripts only: the package's script folders
    // also hold binaries, helper modules, and sample exports that are not entries.
    let mut scripts = Vec::new();
    let script_dir = root.join("script");
    let wanted = |path: &PathBuf| {
        path.extension()
            .is_some_and(|ext| ext == "obj" || ext == "anm")
    };
    if let Ok(entries) = std::fs::read_dir(&script_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if is_dir {
                if let Ok(inner) = std::fs::read_dir(&path) {
                    scripts.extend(inner.flatten().map(|file| file.path()).filter(wanted));
                }
            } else if wanted(&path) {
                scripts.push(path);
            }
        }
    }
    for path in scripts {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let (file, source) = ScriptFile::parse_with_source(&bytes, ScriptFormat::Classic);
        let directory = path.parent().map(Path::to_path_buf);
        for entry in &file.entries {
            let Some(body) = entry.source(&source) else {
                continue;
            };
            entries += 1;
            let tracks = entry
                .tracks
                .iter()
                .map(|track| (track.lua_name.clone(), track.default))
                .collect::<Vec<_>>();
            let checks = entry
                .checks
                .iter()
                .map(|check| (check.lua_name.clone(), check.default))
                .collect::<Vec<_>>();
            let dialog = compose_dialog_defaults(entry);
            let context = freya_nle_core::exo::ScriptDrawContext {
                base: None,
                camera: None,
                pixels: None,
                script_name: String::new(),
                module_dir: directory.as_deref(),
                module_root: catalog.module_root(),
                module_encoding: catalog.classic_encoding(),
                tracks: &tracks,
                checks: &checks,
                param: entry.param.as_deref(),
                dialog: dialog.as_deref(),
                frame: 0,
                totalframe: 30,
                fps: 30.0,
                screen: (1920, 1080),
                layer: 1,
                object_id: entries as i64,
            };
            let is_animation = path.extension().is_some_and(|ext| ext == "anm");
            if is_animation {
                animation_entries += 1;
            }
            match freya_nle_core::exo::evaluate_script_draw(body, &context, &budget) {
                Ok(output) => {
                    evaluated += 1;
                    if output.draws.is_empty() {
                        no_draws += 1;
                        if is_animation {
                            animation_mutations += 1;
                        }
                    }
                }
                Err(freya_nle_core::exo::ScriptDrawError::Unsupported(api)) => {
                    *unsupported.entry(api).or_default() += 1;
                }
                Err(freya_nle_core::exo::ScriptDrawError::Runtime(message)) => {
                    runtime_errors += 1;
                    if runtime_samples.len() < 12
                        && !runtime_samples
                            .iter()
                            .any(|(seen, _): &(String, String)| *seen == message)
                    {
                        runtime_samples.push((message, path.display().to_string()));
                    }
                }
                Err(_) => {}
            }
        }
    }
    eprintln!(
        "entries: {entries} (animation: {animation_entries}), evaluated: {evaluated} \
         (no draws: {no_draws}, animation mutations: {animation_mutations}), \
         runtime errors: {runtime_errors}, unsupported: {unsupported:?}"
    );
    for (message, path) in &runtime_samples {
        eprintln!("  runtime error: {message} ({path})");
    }
    // Today's honest floor: the corpus runs with neutral parameters, and the entries
    // that fail name a real gap (`obj.drawpoly`, cross-entry state sharing, the pixel
    // APIs). The assertion guards against a regression that silently drops what
    // already runs; raising it is the job of the follow-up API work, not of the test.
    assert!(entries > 100, "the corpus scan found too few entries");
    assert!(
        evaluated * 100 >= entries * 33,
        "only {evaluated} of {entries} entries evaluate"
    );
    assert!(
        animation_mutations * 100 >= animation_entries * 15,
        "only {animation_mutations} of {animation_entries} animation entries mutate"
    );
}

#[test]
#[ignore = "needs an AviUtl package; set AVIUTL_SAMPLES to its root"]
fn shipped_exo_scripts_resolve_evaluate_and_render_draws() {
    let root =
        std::env::var("AVIUTL_SAMPLES").expect("set AVIUTL_SAMPLES to the AviUtl package root");
    let root = Path::new(&root);
    let (catalog, _) = EffectCatalog::load();
    let scripts = ScriptCatalog::scan(root);

    let mut files_with_scripts = 0;
    let mut total_script_clips = 0;
    let mut evaluated_draws = 0;
    let mut evaluated_mutations = 0;
    let mut failures = Vec::new();
    for path in object_files(root) {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(file) = ExoFile::parse(&bytes) else {
            continue;
        };
        let scene = scene_for(&file);
        let outcome = plan_import_with_scripts(
            &file,
            &scene,
            &empty_project(&file, &scene),
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        );
        if outcome.report.scripts == 0 {
            continue;
        }
        files_with_scripts += 1;
        total_script_clips += outcome.report.scripts;
        // Bake a mid frame and evaluate every script plan the real file produced.
        let mut document = empty_project(&file, &scene);
        document.clips = outcome.clips.clone();
        let Ok(mut plan) = freya_nle_core::api::SceneRenderPlan::from_document(&document, scene.id)
        else {
            failures.push(format!("{}: scene missing", path.display()));
            continue;
        };
        let frame = plan.evaluate(file.header.length.max(1) / 2);
        for layer in &frame.layers {
            if let Some(script) = &layer.script {
                match script.evaluate(&freya_nle_core::exo::ScriptDrawBudget::default()) {
                    Ok(output) => {
                        if output.draws.is_empty() {
                            evaluated_mutations += 1;
                        } else {
                            evaluated_draws += 1;
                        }
                    }
                    Err(error) => failures.push(format!(
                        "{}: clip #{}: {error}",
                        path.display(),
                        layer.clip_id
                    )),
                }
            }
        }
    }
    eprintln!(
        "files with scripts: {files_with_scripts}, script clips: {total_script_clips}, \
         evaluated with draws: {evaluated_draws}, mutation-only: {evaluated_mutations}, \
         failures: {failures:?}"
    );
    // The Undofish easing demos ship custom objects and animation effects that the
    // package resolves; at least one must produce actual draws.
    assert!(
        evaluated_draws > 0,
        "no shipped script produced draws (failures: {failures:?})"
    );
}
