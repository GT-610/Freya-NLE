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
//! Set `AVIUTL_REFERENCE_CN=1` only for the unmodified CN 1.17b corpus to check
//! its named animations and absolute evaluation floors in addition to percentages.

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
    if outcome.report.translated
        + outcome.report.scripts
        + outcome.report.disabled_scripts
        + outcome.report.placeholders
        == 0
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
            if !matches!(
                effect.id.as_str(),
                PLACEHOLDER_ID | "aviutl_script" | "aviutl_anm_script"
            ) {
                continue;
            }
            let named = effect
                .params
                .get("exoDisplayName")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty());
            if !named {
                problems.push(format!("[{index}] an imported item lost its name"));
            }
            if effect.id == PLACEHOLDER_ID && effect.enabled {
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
            "{missing_descriptions} resolved item(s) lacked descriptions; the import reported omitting {}",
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
    // Retain the original empty-object baseline and separately exercise loops
    // and geometry that only run with a non-empty animation source.
    probe_script_entries((0, 0));
    probe_script_entries((320, 180));
}

fn probe_script_entries(size: (u32, u32)) {
    use freya_nle_core::exo::{
        ScriptDrawError, evaluate_script_animation_with_size, evaluate_script_draw,
    };
    let root =
        std::env::var("AVIUTL_SAMPLES").expect("set AVIUTL_SAMPLES to the AviUtl package root");
    let root = Path::new(&root);
    let catalog = ScriptCatalog::scan(root);

    let mut entries = 0usize;
    let mut evaluated = 0usize;
    let mut animation_entries = 0usize;
    let mut animation_mutations = 0usize;
    let mut animation_draw_free = 0usize;
    let mut filtered_animations = 0usize;
    let trace = std::env::var_os("AVIUTL_TRACE_ENTRIES").is_some();
    let reference_cn = std::env::var("AVIUTL_REFERENCE_CN").as_deref() == Ok("1");
    let mut expected_paths = vec!["随机轨道", "随机轨道_方向"];
    let neutral = freya_nle_core::api::EvaluatedTransform::default();
    let mut expected_mutations = BTreeMap::from([
        ("圆轨运动@动画效果1", 0),
        ("伸缩入场@动画效果1", 0),
        ("弹跳循环@动画效果2", 15),
    ]);
    let mut unsupported: BTreeMap<String, usize> = BTreeMap::new();
    let mut runtime_errors = 0usize;
    let mut runtime_samples: Vec<(String, String)> = Vec::new();
    let mut no_draws = 0usize;
    let mut budget_errors = 0usize;
    let mut needs_pixels = 0usize;
    let mut needs_media = 0usize;
    let mut invalid_inputs = 0usize;
    let silence = std::sync::Arc::new(
        freya_nle_core::exo::ScriptAudio::from_stereo(48_000, &[0.0; 3200]).unwrap(),
    );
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
    scripts.sort();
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
            let base = freya_nle_core::exo::ScriptBaseValues {
                zoom: 100.0,
                alpha: 1.0,
                ..Default::default()
            };
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let mut context = freya_nle_core::exo::ScriptDrawContext {
                options: Default::default(),
                saving: false,
                base: Some(&base),
                camera: None,
                pixels: None,
                script_name: if entry.name.is_empty() {
                    stem.to_owned()
                } else {
                    format!("{}{}", entry.name, stem)
                },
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
            let budget = freya_nle_core::exo::ScriptDrawBudget::new(4_000_000);
            assert!(budget.supply_audio(silence.clone()));
            let evaluate = |context: &freya_nle_core::exo::ScriptDrawContext<'_>| {
                if is_animation {
                    evaluate_script_animation_with_size(body, context, &budget, size)
                } else {
                    evaluate_script_draw(body, context, &budget)
                }
            };
            let result = evaluate(&context);
            if reference_cn
                && matches!(
                    context.script_name.as_str(),
                    "临时保存@临时保存读取"
                        | "临时保存(4面)@临时保存读取"
                        | "帧缓存覆盖@白水动画"
                        | "4:3转换（16:9专用）@白水物件"
                )
            {
                use freya_nle_core::exo::ScriptBufferTransfer;
                let captures = result
                    .as_ref()
                    .unwrap()
                    .buffer_ops
                    .iter()
                    .filter_map(|op| match &op.transfer {
                        ScriptBufferTransfer::CaptureFrame {
                            destination,
                            width,
                            height,
                            ..
                        } => Some((destination.as_ref(), *width, *height)),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                match context.script_name.as_str() {
                    "4:3转换（16:9专用）@白水物件" => {
                        assert_eq!(captures.len(), 3);
                        assert_eq!(captures[2], ("obj", 1440, 1080));
                    }
                    "临时保存(4面)@临时保存读取" => {
                        assert_eq!(captures, [("obj", 1920, 1080)])
                    }
                    _ => assert_eq!(captures, [("tmp", 1920, 1080)]),
                }
            }
            if reference_cn
                && matches!(
                    context.script_name.as_str(),
                    "对角线裁剪"
                        | "主体@裁剪擦除"
                        | "线性擦除@新式效果1"
                        | "单侧模糊@动画效果1"
                        | "中心百叶窗@动画效果2"
                        | "随机百叶窗EX@动画效果2"
                        | "ADC_斜向裁剪@缓动"
                )
            {
                use freya_nle_core::exo::{ScriptEffectCall, ScriptFilter};
                let output = result.as_ref().unwrap();
                let clips = output.effects.iter().any(|call| {
                    matches!(
                        call,
                        ScriptEffectCall::LayerFilter(ScriptFilter::DiagonalClip { .. })
                    )
                });
                assert_eq!(clips, size != (0, 0), "{}", context.script_name);
                if size != (0, 0) && context.script_name == "对角线裁剪" {
                    assert_eq!(
                        output.effects,
                        [ScriptEffectCall::LayerFilter(ScriptFilter::DiagonalClip {
                            center: [0.0; 2],
                            angle: 29.3,
                            width: 0.0,
                            blur: 1.0
                        })]
                    );
                }
            }
            if reference_cn && context.script_name == "轮廓提取" {
                use freya_nle_core::exo::{ScriptBufferTransfer, ScriptFilter};
                // The first size expression is 0/0. Its integer track clamps
                // to a no-op and all eight luma slices must still draw.
                let output = result.as_ref().unwrap();
                assert_eq!(output.draws.len(), 8);
                assert_eq!(
                    output
                        .buffer_ops
                        .iter()
                        .filter(|op| matches!(
                            op.transfer,
                            ScriptBufferTransfer::FilterObject(ScriptFilter::LumaKey { .. })
                        ))
                        .count(),
                    8
                );
            }
            if reference_cn && context.script_name == "噪波蒙版@噪波遮罩ver2" {
                use freya_nle_core::exo::{
                    ScriptBlend, ScriptBufferTransfer, ScriptDrawTarget, ScriptFilter,
                };
                let output = result.as_ref().unwrap();
                let filters = output
                    .buffer_ops
                    .iter()
                    .filter_map(|op| match op.transfer {
                        ScriptBufferTransfer::FilterObject(f) => Some(f),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert!(matches!(
                    filters.as_slice(),
                    [
                        ScriptFilter::Noise(_),
                        ScriptFilter::ColorCorrection(_),
                        ScriptFilter::ColorCorrection(_),
                        ScriptFilter::Blur { .. }
                    ]
                ));
                assert!(output.implicit_draw);
                assert_eq!(output.draws.len(), 2);
                assert_eq!(output.draws[0].target, ScriptDrawTarget::Temp);
                assert_eq!(output.draws[0].blend, ScriptBlend::AlphaSub);
                assert_eq!(output.draws[1].target, ScriptDrawTarget::Frame);
            }
            if reference_cn && context.script_name == "透过叶子的阳光@自定义物件" {
                use freya_nle_core::exo::{ScriptBufferTransfer, ScriptFilter, ScriptGlow};
                use freya_nle_render::{TextRasterizer, rasterize_script_object};
                // On a small canvas the default 100 px blur spreads every
                // ray below the 44% light threshold. Keep the highlights.
                let narrow = [("track0".to_owned(), 1.0)];
                let small = freya_nle_core::exo::ScriptDrawContext {
                    screen: (320, 180),
                    tracks: &narrow,
                    script_name: context.script_name.clone(),
                    options: Default::default(),
                    pixels: None,
                    ..context
                };
                let mut output = evaluate(&small).unwrap();
                let text = TextRasterizer::new();
                let lit = rasterize_script_object(&output, (320, 180), &text, 0.0).unwrap();
                let last = output.buffer_ops.pop().unwrap();
                assert_eq!(
                    last.transfer,
                    ScriptBufferTransfer::FilterObject(ScriptFilter::Glow(ScriptGlow {
                        intensity: 697,
                        radius: 554,
                        threshold: 440,
                        ..Default::default()
                    }))
                );
                let unlit = rasterize_script_object(&output, (320, 180), &text, 0.0).unwrap();
                let peak = unlit.rgba.iter().skip(3).step_by(4).max().unwrap();
                assert!(*peak > 112, "max alpha {peak}");
                assert!(
                    lit.rgba
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(unlit.rgba.as_chunks::<4>().0)
                        .any(|(a, b)| a[3] > b[3])
                );
            }
            if reference_cn && context.script_name == "振动Plus@动画效果1" {
                context.frame = 15;
                let mid = evaluate(&context).unwrap();
                assert!(
                    mid.effects.is_empty() && mid.buffer_ops.is_empty() && mid.draws.is_empty()
                );
                assert_eq!(
                    neutral.with_script_animation(&mid) == neutral,
                    size == (0, 0)
                );
                context.frame = 29;
                evaluate(&context).unwrap();
                context.frame = 15;
                assert_eq!(mid, evaluate(&context).unwrap());
                context.frame = 0;
            }
            if reference_cn && context.script_name == "仿twitch@动画效果1" {
                // Isolate the two vibration calls from the optional flash.
                let mut quiet = tracks.clone();
                quiet.iter_mut().find(|(k, _)| k == "track0").unwrap().1 = 100.0;
                let t = evaluate(&freya_nle_core::exo::ScriptDrawContext {
                    tracks: &quiet,
                    frame: 15,
                    script_name: context.script_name.clone(),
                    options: Default::default(),
                    pixels: None,
                    ..context
                })
                .unwrap()
                .transform;
                let expected = if size == (0, 0) {
                    [0.0; 3]
                } else {
                    [-114550.0, -583900.0, -669750.0]
                };
                assert_eq!([t.ox, t.oy, t.oz].map(|n| n * 4096.0), expected);
            }
            if reference_cn && context.script_name == "随机字组" {
                use freya_nle_core::exo::ScriptResource;
                // The preset re-seeds for every character, then skips i draws.
                for (frame, expected) in [(0, "MhDOSN"), (3, "dKqeYS"), (0, "MhDOSN")] {
                    context.frame = frame;
                    let output = evaluate(&context).unwrap();
                    let Some(ScriptResource::Text { text, .. }) = &output.draws[0].resource else {
                        panic!("expected shuffled text at frame {frame}");
                    };
                    assert_eq!(text.as_ref(), expected);
                }
            }
            if trace {
                let status = match &result {
                    Ok(out) => {
                        format!("ok draws={} effects={}", out.draws.len(), out.effects.len())
                    }
                    Err(ScriptDrawError::NeedsPixels { .. }) => "pixels".into(),
                    Err(err) => err.to_string().replace(['\n', '\r', '\t'], " "),
                };
                eprintln!(
                    "entry\t{}\t{}\t{status}\t{size:?}",
                    path.strip_prefix(root).unwrap_or(&path).display(),
                    context.script_name
                );
            }
            match result {
                Ok(mut output) => {
                    evaluated += 1;
                    if reference_cn && expected_paths.contains(&context.script_name.as_str()) {
                        assert_eq!(output.draws.len(), 3);
                        // The directional preset samples another frame ahead
                        // for its angle, including beyond the current segment.
                        context.frame = 17;
                        let later = evaluate(&context).unwrap();
                        assert_eq!(later.draws.len(), 3);
                        assert_ne!(output.draws[0].transform.ox, later.draws[0].transform.ox);
                        assert_eq!(later.draws, evaluate(&context).unwrap().draws);
                        expected_paths.retain(|name| *name != context.script_name);
                    }
                    if !output.draws.is_empty() {
                        continue;
                    }
                    no_draws += 1;
                    if !is_animation {
                        continue;
                    }
                    animation_draw_free += 1;
                    // A neutral opening frame need not move. Probe the middle and
                    // end too, counting only changes the bake would actually apply.
                    let key = context.script_name.as_str();
                    let mut changed = false;
                    let mut filtered = false;
                    for frame in [0, 15, 29] {
                        if frame != 0 {
                            context.frame = frame;
                            output = match evaluate(&context) {
                                Ok(sample) => sample,
                                Err(ScriptDrawError::Budget) => {
                                    budget_errors += 1;
                                    break;
                                }
                                Err(_) => continue,
                            };
                        }
                        filtered |= output.draws.is_empty()
                            && output.buffer_ops.is_empty()
                            && output.effects.iter().any(|call| {
                                matches!(
                                    call,
                                    freya_nle_core::exo::ScriptEffectCall::LayerFilter(_)
                                )
                            });
                        if neutral.with_script_animation(&output) != neutral {
                            changed = true;
                            if expected_mutations.get(key) == Some(&frame) {
                                expected_mutations.remove(key);
                            }
                            if filtered && !expected_mutations.contains_key(key) {
                                break;
                            }
                        }
                    }
                    animation_mutations += usize::from(changed);
                    filtered_animations += usize::from(filtered);
                }
                Err(ScriptDrawError::Unsupported(api)) => {
                    *unsupported.entry(api).or_default() += 1;
                }
                Err(ScriptDrawError::Runtime(message)) => {
                    runtime_errors += 1;
                    if runtime_samples.len() < 12
                        && !runtime_samples
                            .iter()
                            .any(|(seen, _): &(String, String)| *seen == message)
                    {
                        runtime_samples.push((message, path.display().to_string()));
                    }
                }
                Err(ScriptDrawError::Budget) => budget_errors += 1,
                Err(ScriptDrawError::NeedsAudio) => {
                    panic!("missing supplied audio for {}", context.script_name)
                }
                Err(ScriptDrawError::NeedsMedia) => needs_media += 1,
                Err(ScriptDrawError::NeedsPixels { .. }) => needs_pixels += 1,
                Err(ScriptDrawError::InvalidInput) => invalid_inputs += 1,
            }
        }
    }
    let unsupported_count = unsupported.values().sum::<usize>();
    eprintln!(
        "object {size:?}, entries: {entries} (animation: {animation_entries}), evaluated: {evaluated} \
         (no draws: {no_draws}, animation draw-free: {animation_draw_free}, animation mutations: {animation_mutations}, filtered animations: {filtered_animations}), \
         runtime errors: {runtime_errors}, budget errors: {budget_errors}, pixel requests: {needs_pixels}, \
         media requests: {needs_media}, invalid inputs: {invalid_inputs}, unsupported ({unsupported_count}): {unsupported:?}"
    );
    for (message, path) in &runtime_samples {
        eprintln!("  runtime error: {message} ({path})");
    }
    // The old execution count included named effects the renderer silently dropped.
    // Keep separate floors for the full CN corpus and mutation-capable evaluations.
    assert!(entries > 100, "the corpus scan found too few entries");
    assert!(
        animation_entries > 0 && animation_draw_free * 100 >= animation_entries * 15,
        "only {animation_draw_free} of {animation_entries} animations evaluate without draws"
    );
    assert!(
        evaluated * 100 >= entries * 30,
        "only {evaluated} of {entries} entries evaluate"
    );
    assert!(
        animation_draw_free > 0 && animation_mutations * 100 >= animation_draw_free * 15,
        "only {animation_mutations} of {animation_draw_free} draw-free animations mutate"
    );
    if reference_cn {
        assert!(
            expected_paths.is_empty(),
            "missing paths: {expected_paths:?}"
        );
        assert!(
            expected_mutations.is_empty(),
            "missing animation changes at specified frames: {expected_mutations:?}"
        );
        // A preset that needs object pixels (including the sand preset) is
        // deferred to the worker, not an unsupported API or a completed draw.
        assert!(
            unsupported_count <= 4
                && !unsupported.contains_key("obj.getaudio")
                && !unsupported.contains_key("obj.load(\"movie\")"),
            "{unsupported:?}"
        );
        let (completed, draw_free, mutations, filtered) = match size {
            (0, 0) => (546, 248, 49, 34),
            (320, 180) => (543, 245, 50, 41),
            _ => unreachable!(),
        };
        assert!(
            evaluated >= completed
                && animation_draw_free >= draw_free
                && animation_mutations >= mutations
                && filtered_animations >= filtered,
            "CN corpus regression at {size:?}: {evaluated} evaluations, {animation_draw_free} draw-free animations, {animation_mutations} mutations, {filtered_animations} filtered animations"
        );
    }
}

fn frame_animation_plan(name: &str) -> freya_nle_core::api::SceneRenderPlan {
    let root = std::env::var("AVIUTL_SAMPLES").unwrap();
    let scripts = ScriptCatalog::scan_with_classic_encoding(
        Path::new(&root),
        Some(freya_nle_core::exo::TextEncoding::Gbk),
    );
    let file = ExoFile::parse(
        format!(
            "[exedit]\nwidth=64\nheight=48\nrate=30\nscale=1\nlength=60\n\
         [0]\nstart=1\nend=60\nlayer=2\n[0.0]\n_name=図形\nサイズ=8\n\
         [0.1]\n_name=动画效果\nname={name}\ntrack2=100\n\
         [0.2]\n_name=标准属性\nX=0\nY=0\n"
        )
        .as_bytes(),
    )
    .unwrap();
    let scene = scene_for(&file);
    let mut project = empty_project(&file, &scene);
    let (catalog, _) = EffectCatalog::load();
    project.clips = plan_import_with_scripts(
        &file,
        &scene,
        &project,
        &catalog,
        Some(&scripts),
        1,
        ImportPlacement::default(),
    )
    .clips;
    freya_nle_core::api::SceneRenderPlan::from_document(&project, scene.id).unwrap()
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_waveform_uses_pcm_to_move_the_drawn_line() {
    use freya_nle_core::exo::ScriptAudio;
    use freya_nle_media::VideoFrame;
    use freya_nle_render::{ScriptFrameBuffer, TextRasterizer, rasterize_animation_with_frame};
    let mut planner = frame_animation_plan("音频波形Plus4@音频");
    let frame = planner.evaluate(0);
    let plan = frame.layers[0].animation.as_ref().unwrap();
    let input = VideoFrame {
        width: 8,
        height: 8,
        rgba: [255, 0, 0, 255].repeat(64),
        timestamp_seconds: 0.0,
    };
    let text = TextRasterizer::new();
    let render = |level: i16| {
        let audio = std::sync::Arc::new(
            ScriptAudio::from_stereo(48_000, &vec![f32::from(level) / 32768.; 3200]).unwrap(),
        );
        let mut read = || Ok(audio.clone());
        let mut backdrop = ScriptFrameBuffer::default().with_audio(&mut read);
        let (image, _) = rasterize_animation_with_frame(plan, &input, None, &text, &mut backdrop)
            .unwrap()
            .unwrap();
        assert_eq!((image.width, image.height), (100, 100));
        // The default sharpen option also places alternating vertices on
        // the baseline. Compare the upper edge of the line, not the baseline.
        image
            .rgba
            .as_chunks::<400>()
            .0
            .iter()
            .position(|row| {
                row.as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| p[1] == 255 && p[3] > 128)
            })
            .unwrap()
    };
    assert_eq!(render(0), 48);
    assert_eq!(render(5000), 48);
    // At 150% height the two peaks rise 15 and 30 pixels. The sloped
    // segments cover one fewer edge row than the flat, overlapping line.
    assert_eq!(render(7000), 34);
    assert_eq!(render(9000), 19);
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_sand_writes_only_the_screen_and_blends_against_the_backdrop() {
    use freya_nle_core::exo::ScriptPixels;
    use freya_nle_media::VideoFrame;
    use freya_nle_render::{ScriptFrameBuffer, TextRasterizer, rasterize_animation_with_frame};
    let mut planner = frame_animation_plan("沙尘化_CN");
    let mut input = VideoFrame {
        width: 16,
        height: 16,
        rgba: [255, 0, 0, 255].repeat(16 * 16),
        timestamp_seconds: 0.0,
    };
    input.rgba[3] = 0;
    input.rgba[7] = 128;
    let text = TextRasterizer::new();
    for time in [0, 1] {
        let frame = planner.evaluate(time);
        let animation = frame.layers[0].animation.as_ref().unwrap();
        let mut calls = 0;
        let mut capture = || {
            calls += 1;
            Ok(ScriptPixels {
                width: 64,
                height: 48,
                rgba: [0, 0, 255, 255].repeat(64 * 48),
            })
        };
        let mut backdrop = ScriptFrameBuffer::new(&mut capture);
        let (image, _) =
            rasterize_animation_with_frame(animation, &input, None, &text, &mut backdrop)
                .unwrap()
                .unwrap();
        assert!(image.rgba.iter().all(|&b| b == 0));
        let overlay = backdrop.into_overlay().unwrap();
        assert_eq!(calls, 1);
        assert_eq!((overlay.width, overlay.height), (64, 48));
        let pixels = overlay.rgba.as_chunks::<4>().0;
        if time == 0 {
            for y in 0..48 {
                for x in 0..64 {
                    let expected = match (x, y) {
                        (24, 16) => [0; 4],
                        (25, 16) => [128, 0, 127, 255],
                        (24..40, 16..32) => [255, 0, 0, 255],
                        _ => [0; 4],
                    };
                    assert_eq!(pixels[y * 64 + x], expected, "{x},{y}");
                }
            }
        } else {
            // After one frame the escaping particles add onto the blue scene.
            assert!(pixels[..16 * 64].iter().any(|p| p[0] > 200 && p[2] > 200));
        }
    }
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_frame_overlay_masks_the_actual_backdrop_with_the_input_object() {
    use freya_nle_core::exo::ScriptPixels;
    use freya_nle_media::VideoFrame;
    use freya_nle_render::{ScriptFrameBuffer, TextRasterizer, rasterize_animation_with_frame};
    let mut planner = frame_animation_plan("帧缓存覆盖@白水动画");
    let frame = planner.evaluate(0);
    let animation = frame.layers[0].animation.as_ref().unwrap();
    let input = VideoFrame {
        width: 16,
        height: 16,
        rgba: [255, 0, 0, 255].repeat(16 * 16),
        timestamp_seconds: 0.0,
    };
    let mut capture = || {
        Ok(ScriptPixels {
            width: 64,
            height: 48,
            rgba: [32, 96, 160, 255].repeat(64 * 48),
        })
    };
    let (image, _) = rasterize_animation_with_frame(
        animation,
        &input,
        None,
        &TextRasterizer::new(),
        &mut ScriptFrameBuffer::new(&mut capture),
    )
    .unwrap()
    .unwrap();
    assert_eq!((image.width, image.height), (64, 48));
    let pixels = image.rgba.as_chunks::<4>().0;
    for y in 0..48 {
        for x in 0..64 {
            let expected = if (24..40).contains(&x) && (16..32).contains(&y) {
                [32, 96, 160, 255]
            } else {
                [0; 4]
            };
            assert_eq!(pixels[y * 64 + x], expected, "{x},{y}");
        }
    }
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_depth_effect_uses_the_default_view_without_enabling_a_camera() {
    let root = std::env::var("AVIUTL_SAMPLES").unwrap();
    let scripts = ScriptCatalog::scan_with_classic_encoding(
        Path::new(&root),
        Some(freya_nle_core::exo::TextEncoding::Gbk),
    );
    let file = ExoFile::parse(
        "[exedit]\nwidth=640\nheight=360\nrate=30\nscale=1\nlength=60\n\
         [0]\nstart=1\nend=60\nlayer=1\n[0.0]\n_name=図形\nサイズ=20\n\
         [0.1]\n_name=动画效果\nname=TA-深度效果器@TA-Track\ntrack2=-150\n\
         [0.2]\n_name=标准属性\nX=0\nY=0\n"
            .as_bytes(),
    )
    .unwrap();
    let scene = scene_for(&file);
    let mut project = empty_project(&file, &scene);
    let (catalog, _) = EffectCatalog::load();
    project.clips = plan_import_with_scripts(
        &file,
        &scene,
        &project,
        &catalog,
        Some(&scripts),
        1,
        ImportPlacement::default(),
    )
    .clips;
    let mut planner =
        freya_nle_core::api::SceneRenderPlan::from_document(&project, scene.id).unwrap();
    let frame = planner.evaluate(0);
    // The object is 150 px behind the focus plane: 100 px in focus,
    // then halfway through the 100 px transition towards the far colour.
    let layer = &frame.layers[0];
    assert_eq!(layer.transform.scale_percent, 150.0);
    let tint = layer.effects.iter().find(|e| e.id == "monochrome").unwrap();
    assert_eq!(tint.params["color"], "#f9344c");
    assert_eq!(tint.params["strength"], 50.0);
    assert_eq!(tint.params["preserveLuma"], false);
    let blur = layer
        .effects
        .iter()
        .find(|e| e.id == "aviutl_blur")
        .unwrap();
    assert_eq!(blur.params["radiusX"], 5);
    assert_eq!(blur.params["radiusY"], 5);
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_radial_fade_expands_midway_and_stops_after_the_entrance() {
    use freya_nle_media::VideoFrame;
    use freya_nle_render::{TextRasterizer, rasterize_animation};

    let root = std::env::var("AVIUTL_SAMPLES").unwrap();
    let scripts = ScriptCatalog::scan_with_classic_encoding(
        Path::new(&root),
        Some(freya_nle_core::exo::TextEncoding::Gbk),
    );
    let file = ExoFile::parse(
        "[exedit]\nwidth=640\nheight=360\nrate=30\nscale=1\nlength=60\n\
         [0]\nstart=1\nend=60\nlayer=1\n[0.0]\n_name=図形\nサイズ=8\n\
         [0.1]\n_name=动画效果\nname=缩放&放射模糊@淡化+α\ntrack0=10\ntrack1=100\ntrack2=100\ntrack3=100\n\
         [0.2]\n_name=标准属性\nX=0\nY=0\n".as_bytes(),
    ).unwrap();
    let scene = scene_for(&file);
    let mut project = empty_project(&file, &scene);
    let (catalog, _) = EffectCatalog::load();
    project.clips = plan_import_with_scripts(
        &file,
        &scene,
        &project,
        &catalog,
        Some(&scripts),
        1,
        ImportPlacement::default(),
    )
    .clips;
    let mut planner =
        freya_nle_core::api::SceneRenderPlan::from_document(&project, scene.id).unwrap();
    let input = VideoFrame {
        width: 16,
        height: 16,
        rgba: [255, 0, 0, 255].repeat(16 * 16),
        timestamp_seconds: 5.0 / 30.0,
    };
    let frame = planner.evaluate(5);
    let animation = frame.layers[0].animation.as_ref().unwrap();
    let (image, delta) = rasterize_animation(animation, &input, None, &TextRasterizer::new())
        .unwrap()
        .unwrap();
    assert_eq!((delta.opacity, delta.scale_percent), (0.5, 150.0));
    assert_eq!((image.width, image.height), (32, 32));
    let row = &image.rgba.as_chunks::<4>().0[16 * 32..17 * 32];
    assert_eq!(
        [row[7][3], row[8][3], row[23][3], row[24][3]],
        [192, 255, 255, 192]
    );
    assert!(planner.evaluate(10).layers[0].animation.is_none());
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_ta_easing_uses_the_builtin_curve_without_a_settings_file() {
    use freya_nle_media::VideoFrame;
    use freya_nle_render::{TextRasterizer, rasterize_animation};

    let root = std::env::var("AVIUTL_SAMPLES").unwrap();
    let scripts = ScriptCatalog::scan_with_classic_encoding(
        Path::new(&root),
        Some(freya_nle_core::exo::TextEncoding::Gbk),
    );
    let file = ExoFile::parse(
        "[exedit]\nwidth=640\nheight=360\nrate=30\nscale=1\nlength=90\n\
         [0]\nstart=1\nend=90\nlayer=1\n[0.0]\n_name=図形\nサイズ=16\n\
         [0.1]\n_name=动画效果\nname=TA-缓动@TA-Easing\ntrack0=1\nparam=local beki=-2;local fade=-1;local RS=100;\n\
         [0.2]\n_name=标准属性\nX=0\nY=0\n"
            .as_bytes(),
    )
    .unwrap();
    let scene = scene_for(&file);
    let mut project = empty_project(&file, &scene);
    let (catalog, _) = EffectCatalog::load();
    project.clips = plan_import_with_scripts(
        &file,
        &scene,
        &project,
        &catalog,
        Some(&scripts),
        1,
        ImportPlacement::default(),
    )
    .clips;
    let mut planner =
        freya_nle_core::api::SceneRenderPlan::from_document(&project, scene.id).unwrap();
    let frame = planner.evaluate(15);
    let animation = frame.layers[0].animation.as_ref().unwrap();
    let input = VideoFrame {
        width: 16,
        height: 16,
        rgba: [20, 100, 200, 255].repeat(16 * 16),
        timestamp_seconds: 0.5,
    };
    let (image, delta) = rasterize_animation(animation, &input, None, &TextRasterizer::new())
        .unwrap()
        .unwrap();
    // Halfway through the entrance, easing.inQuad gives 1/4 opacity and
    // 3/4 of the initial translation and extra horizontal stretch.
    assert_eq!((delta.opacity, delta.y), (0.25, 15.0));
    assert_eq!((image.width, image.height), (28, 16));
    assert_eq!(&image.rgba[4 * (8 * 28 + 14)..][..4], &[20, 100, 200, 255]);
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_fill_uses_the_default_or_saved_color() {
    let root = std::env::var("AVIUTL_SAMPLES").unwrap();
    let scripts = ScriptCatalog::scan_with_classic_encoding(
        Path::new(&root),
        freya_nle_core::exo::TextEncoding::from_legacy_code_page(936),
    );
    let (catalog, _) = EffectCatalog::load();
    for (parameter, expected) in [("", 0xffffff), ("param=local color=0x234567;", 0x234567)] {
        let file = ExoFile::parse(
            format!(
                "[exedit]\nwidth=640\nheight=360\nrate=30\nscale=1\nlength=60\n\
        [0]\nstart=1\nend=60\nlayer=1\n[0.0]\n_name=図形\nサイズ=100\n\
        [0.1]\n_name=动画效果\nname=填充@动画效果1\n{parameter}\n\
        [0.2]\n_name=标准属性\nX=0\nY=0\n"
            )
            .as_bytes(),
        )
        .unwrap();
        let scene = scene_for(&file);
        let mut project = empty_project(&file, &scene);
        project.clips = plan_import_with_scripts(
            &file,
            &scene,
            &project,
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        )
        .clips;
        let mut planner =
            freya_nle_core::api::SceneRenderPlan::from_document(&project, scene.id).unwrap();
        let frame = planner.evaluate(0);
        let fill = frame.layers[0]
            .effects
            .iter()
            .find(|e| e.id == "aviutl_gradient")
            .unwrap();
        assert_eq!(
            fill.params["gradient"]["colors"],
            serde_json::json!([expected, expected])
        );
    }
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_flare_preserves_three_draws_and_two_distinct_blur_passes() {
    let root = std::env::var("AVIUTL_SAMPLES").unwrap();
    let scripts = ScriptCatalog::scan_with_classic_encoding(
        Path::new(&root),
        Some(freya_nle_core::exo::TextEncoding::Gbk),
    );
    let (catalog, _) = EffectCatalog::load();
    for (name, radii) in [
        ("MBL flare风 ver3", [12, 0]),
        ("MBL flare风 ver3纵", [0, 12]),
    ] {
        let file = ExoFile::parse(
            format!(
                "[exedit]\nwidth=640\nheight=360\nrate=30\nscale=1\nlength=60\n\
        [0]\nstart=1\nend=60\nlayer=1\n[0.0]\n_name=図形\nサイズ=100\n\
        [0.1]\n_name=动画效果\nname={name}\ntrack1=12\n\
        [0.2]\n_name=标准属性\nX=0\nY=0\n"
            )
            .as_bytes(),
        )
        .unwrap();
        let scene = scene_for(&file);
        let mut project = empty_project(&file, &scene);
        project.clips = plan_import_with_scripts(
            &file,
            &scene,
            &project,
            &catalog,
            Some(&scripts),
            1,
            ImportPlacement::default(),
        )
        .clips;
        let mut planner =
            freya_nle_core::api::SceneRenderPlan::from_document(&project, scene.id).unwrap();
        let frame = planner.evaluate(0);
        let passes = frame.layers[0]
            .effects
            .iter()
            .filter(|e| {
                matches!(
                    e.id.as_str(),
                    "aviutl_draw" | "aviutl_luma_key" | "aviutl_blur" | "monochrome"
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            passes.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            [
                "aviutl_draw",
                "aviutl_luma_key",
                "aviutl_blur",
                "aviutl_draw",
                "aviutl_luma_key",
                "aviutl_blur",
                "monochrome",
                "aviutl_draw"
            ],
            "{name}"
        );
        for i in [2, 5] {
            let p = &passes[i].params;
            assert_eq!(p["radiusX"], radii[0]);
            assert_eq!(p["radiusY"], radii[1]);
            assert_eq!(p["glow"], 60);
            assert_eq!(p["fixed"], true);
        }
        assert_eq!(passes[0].params["first"], true);
        assert_eq!(passes[3].params["blend"], 1);
        assert_eq!(passes[7].params["last"], true);
    }
}

fn mobject_stack(middle: Option<&str>) -> freya_nle_core::api::SceneRenderPlan {
    let root = std::env::var("AVIUTL_SAMPLES").unwrap();
    let scripts = ScriptCatalog::scan_with_classic_encoding(
        Path::new(&root),
        freya_nle_core::exo::TextEncoding::from_legacy_code_page(936),
    );
    let receiver = 2 + usize::from(middle.is_some());
    let extra = middle
        .map(|name| format!("[0.2]\n_name=动画效果\nname={name}\ntrack2=100\n"))
        .unwrap_or_default();
    let file = ExoFile::parse(
        format!(
            "[exedit]\nwidth=640\nheight=360\nrate=30\nscale=1\nlength=60\n\
             [0]\nstart=1\nend=60\nlayer=1\n[0.0]\n_name=図形\nサイズ=100\n\
             [0.1]\n_name=动画效果\nname=点@Mobject\n\
             {extra}[0.{receiver}]\n_name=动画效果\nname=接受@Mobject\ntrack0=2\ntrack1=300\n\
             [0.{}]\n_name=标准属性\nX=50\nY=20\n",
            receiver + 1
        )
        .as_bytes(),
    )
    .unwrap();
    let scene = scene_for(&file);
    let mut project = empty_project(&file, &scene);
    let (catalog, _) = EffectCatalog::load();
    let outcome = plan_import_with_scripts(
        &file,
        &scene,
        &project,
        &catalog,
        Some(&scripts),
        1,
        ImportPlacement::default(),
    );
    assert_eq!(outcome.report.scripts, receiver, "{:?}", outcome.report);
    project.clips = outcome.clips;
    freya_nle_core::api::SceneRenderPlan::from_document(&project, scene.id).unwrap()
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_mobject_entries_share_coordinates_in_a_stack() {
    let mut planner = mobject_stack(None);
    // The installed receiver reads the point entry's global coordinate. At
    // zero distance it adds the full track0 strength (2) to Lua zoom (1).
    assert_eq!(planner.evaluate(5).layers[0].transform.scale_percent, 300.0);
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_mobject_receiver_reads_its_point_across_a_waveform_retry() {
    use freya_nle_core::exo::ScriptAudio;
    use freya_nle_media::VideoFrame;
    use freya_nle_render::{ScriptFrameBuffer, TextRasterizer, rasterize_animation_with_frame};
    let mut planner = mobject_stack(Some("音频波形Plus4@音频"));
    let frame = planner.evaluate(0);
    let layer = &frame.layers[0];
    assert_eq!(layer.transform.scale_percent, 100.0);
    let input = VideoFrame {
        width: 200,
        height: 200,
        rgba: [255, 0, 0, 255].repeat(200 * 200),
        timestamp_seconds: 0.0,
    };
    let mut reads = 0;
    let mut read = || {
        reads += 1;
        Ok(std::sync::Arc::new(
            ScriptAudio::from_stereo(48_000, &[0.; 3200]).unwrap(),
        ))
    };
    let (image, delta) = rasterize_animation_with_frame(
        layer.animation.as_ref().unwrap(),
        &input,
        None,
        &TextRasterizer::new(),
        &mut ScriptFrameBuffer::default().with_audio(&mut read),
    )
    .unwrap()
    .unwrap();
    assert_eq!(reads, 1);
    assert_eq!((image.width, image.height), (100, 100));
    assert_eq!(delta.scale_percent, 300.0);
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_blinds_emit_four_ordered_negative_width_cuts() {
    let root = std::env::var("AVIUTL_SAMPLES").unwrap();
    let scripts = ScriptCatalog::scan_with_classic_encoding(
        Path::new(&root),
        freya_nle_core::exo::TextEncoding::from_legacy_code_page(936),
    );
    let file = ExoFile::parse(
        "[exedit]\nwidth=640\nheight=360\nrate=30\nscale=1\nlength=60\n\
        [0]\nstart=1\nend=60\nlayer=1\n[0.0]\n_name=図形\nサイズ=100\n\
        [0.1]\n_name=动画效果\nname=中心百叶窗@动画效果2\ntrack0=8\ntrack1=10\ntrack2=5\n\
        [0.2]\n_name=标准属性\nX=0\nY=0\n"
            .as_bytes(),
    )
    .unwrap();
    let scene = scene_for(&file);
    let mut project = empty_project(&file, &scene);
    let (catalog, _) = EffectCatalog::load();
    let outcome = plan_import_with_scripts(
        &file,
        &scene,
        &project,
        &catalog,
        Some(&scripts),
        1,
        ImportPlacement::default(),
    );
    assert_eq!(outcome.report.scripts, 1, "{:?}", outcome.report);
    project.clips = outcome.clips;
    let mut planner =
        freya_nle_core::api::SceneRenderPlan::from_document(&project, scene.id).unwrap();
    let frame = planner.evaluate(0);
    let cuts = frame.layers[0]
        .effects
        .iter()
        .filter(|e| e.id == "aviutl_diagonal_clip")
        .map(|e| {
            (
                e.params["angle"].as_f64().unwrap(),
                e.params["width"].as_f64().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        cuts,
        [(5.0, -10.0), (50.0, -10.0), (95.0, -10.0), (140.0, -10.0)]
    );
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_convex_polygon_cuts_each_edge_at_the_object_section_vertices() {
    use freya_nle_core::exo::{ScriptBufferTransfer, ScriptFilter, TextEncoding};
    use freya_nle_render::{TextRasterizer, rasterize_script_object};
    use serde_json::json;
    let root = std::env::var("AVIUTL_SAMPLES").unwrap();
    let scripts =
        ScriptCatalog::scan_with_classic_encoding(Path::new(&root), Some(TextEncoding::Gbk));
    let file = ExoFile::parse(
        "[exedit]\nwidth=128\nheight=96\nrate=30\nscale=1\nlength=31\n\
         [0]\nstart=1\nend=31\nlayer=1\n[0.0]\n_name=自定义物件\nname=凸多边形@任意多边形\n\
         [0.1]\n_name=标准属性\nX=0\nY=0\n"
            .as_bytes(),
    )
    .unwrap();
    let scene = scene_for(&file);
    let mut project = empty_project(&file, &scene);
    let (catalog, _) = EffectCatalog::load();
    project.clips = plan_import_with_scripts(
        &file,
        &scene,
        &project,
        &catalog,
        Some(&scripts),
        1,
        ImportPlacement::default(),
    )
    .clips;
    let mut plan = freya_nle_core::api::SceneRenderPlan::from_document(&project, scene.id).unwrap();
    // Coincident endpoints produce a NaN X intercept on each edge. The
    // integer conversion hits the track minimum, not the image centre.
    let frame = plan.evaluate(0);
    let output = frame.layers[0]
        .script
        .as_ref()
        .unwrap()
        .evaluate(&Default::default())
        .unwrap();
    let cuts = output
        .buffer_ops
        .iter()
        .filter_map(|op| match op.transfer {
            ScriptBufferTransfer::FilterObject(filter) => Some(filter),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        cuts,
        [ScriptFilter::DiagonalClip {
            center: [-2000.0, 0.0],
            angle: 180.0,
            width: 0.0,
            blur: 1.0,
        }; 2]
    );
    let text = TextRasterizer::new();
    let rendered = rasterize_script_object(&output, (128, 96), &text, 0.0).unwrap();
    let alpha = |x: i32, y: i32| rendered.rgba[(((y + 48) * 128 + x + 64) * 4 + 3) as usize];
    assert_eq!([-1, 0, 1].map(|y| alpha(0, y)), [0, 63, 255]);
    let clip = &mut project.clips[0];
    clip.extra.insert("midpoints".into(), json!([15]));
    let transform = clip
        .effects
        .iter_mut()
        .find(|e| e.id == "transform")
        .unwrap();
    let track = |mid, end| json!({"start":{"frame":0,"value":0},"points":[{"frame":15,"value":mid},{"frame":30,"value":end}]});
    transform.keyframes = Some(serde_json::Map::from_iter([
        ("x".into(), track(20, 0)),
        ("y".into(), track(0, 10)),
    ]));
    let mut plan = freya_nle_core::api::SceneRenderPlan::from_document(&project, scene.id).unwrap();
    let frame = plan.evaluate(0);
    let output = frame.layers[0]
        .script
        .as_ref()
        .unwrap()
        .evaluate(&Default::default())
        .unwrap();
    assert_eq!(
        output
            .buffer_ops
            .iter()
            .filter(|op| matches!(
                op.transfer,
                ScriptBufferTransfer::FilterObject(ScriptFilter::DiagonalClip { .. })
            ))
            .count(),
        3
    );
    let rendered = rasterize_script_object(&output, (128, 96), &text, 0.0).unwrap();
    let alpha = |x: i32, y: i32| rendered.rgba[(((y + 48) * 128 + x + 64) * 4 + 3) as usize];
    assert_eq!([alpha(0, 0), alpha(1, 0), alpha(0, 1)], [63, 127, 127]);
    assert_eq!([4, 5, 6].map(|y| alpha(10, y)), [253, 126, 1]);
    for (i, p) in rendered.rgba.as_chunks::<4>().0.iter().enumerate() {
        let x = (i % 128) as i32 - 64;
        let y = (i / 128) as i32 - 48;
        if x < 0 || y < 0 || x + 2 * y >= 23 {
            assert_eq!(p[3], 0, "{x},{y}");
        } else if x > 0 && y > 0 && x + 2 * y <= 17 {
            assert_eq!(p[3], 255, "{x},{y}");
        }
    }
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_rounded_line_writes_a_sized_temp_canvas_and_presents_it() {
    use freya_nle_core::exo::{ScriptDrawTarget, TextEncoding};
    use freya_nle_render::{TextRasterizer, evaluate_script_layer, rasterize_script_object};
    let root = std::env::var("AVIUTL_SAMPLES").unwrap();
    let scripts = ScriptCatalog::scan_with_classic_encoding(
        Path::new(&root),
        TextEncoding::from_legacy_code_page(936),
    );
    let file = ExoFile::parse(
        "[exedit]\nwidth=640\nheight=360\nrate=30\nscale=1\nlength=60\n\
        [0]\nstart=1\nend=60\nlayer=1\n[0.0]\n_name=自定义物件\nname=圆角折线文本\n\
        [0.1]\n_name=标准属性\nX=0\nY=0\n"
            .as_bytes(),
    )
    .unwrap();
    let scene = scene_for(&file);
    let mut project = empty_project(&file, &scene);
    let (catalog, _) = EffectCatalog::load();
    let outcome = plan_import_with_scripts(
        &file,
        &scene,
        &project,
        &catalog,
        Some(&scripts),
        1,
        ImportPlacement::default(),
    );
    assert_eq!(outcome.report.scripts, 1, "{:?}", outcome.report);
    project.clips = outcome.clips;
    let mut planner =
        freya_nle_core::api::SceneRenderPlan::from_document(&project, scene.id).unwrap();
    let frame = planner.evaluate(0);
    let script = frame.layers[0].script.as_ref().unwrap();
    let text = TextRasterizer::new();
    let output = evaluate_script_layer(
        script,
        freya_nle_core::exo::ScriptDrawBudget::for_raster(),
        &text,
    )
    .unwrap();
    assert_eq!(
        output.draws.iter().map(|d| d.target).collect::<Vec<_>>(),
        [
            ScriptDrawTarget::Temp,
            ScriptDrawTarget::Temp,
            ScriptDrawTarget::Frame
        ]
    );
    let frame = rasterize_script_object(&output, (640, 360), &text, 0.0).unwrap();
    let pixels = frame.rgba.as_chunks::<4>().0;
    assert!(pixels.iter().filter(|&&p| p == [255, 0, 0, 255]).count() > 100);
    assert!(pixels.iter().any(|p| (1..255).contains(&p[3])));
    assert_eq!(pixels[0], [0; 4]);
}

#[test]
#[ignore = "needs the classic CN 1.17b package; set AVIUTL_SAMPLES to its root"]
fn classic_snow_imports_filters_one_sprite_and_renders_repeatable_frames() {
    use freya_nle_core::exo::{ScriptBufferTransfer, TextEncoding};
    use freya_nle_render::{TextRasterizer, evaluate_script_layer, rasterize_script_object};
    let root = std::env::var("AVIUTL_SAMPLES").unwrap();
    let scripts = ScriptCatalog::scan_with_classic_encoding(
        Path::new(&root),
        TextEncoding::from_legacy_code_page(936),
    );
    let file = ExoFile::parse(
        "[exedit]\nwidth=640\nheight=360\nrate=30\nscale=1\nlength=60\n\
        [0]\nstart=1\nend=60\nlayer=1\n[0.0]\n_name=自定义物件\nname=雪@exedit\n\
        [0.1]\n_name=标准属性\nX=0\nY=0\n"
            .as_bytes(),
    )
    .unwrap();
    let scene = scene_for(&file);
    let mut project = empty_project(&file, &scene);
    let (catalog, _) = EffectCatalog::load();
    let outcome = plan_import_with_scripts(
        &file,
        &scene,
        &project,
        &catalog,
        Some(&scripts),
        1,
        ImportPlacement::default(),
    );
    assert_eq!(outcome.report.scripts, 1, "{:?}", outcome.report);
    project.clips = outcome.clips;
    let mut planner =
        freya_nle_core::api::SceneRenderPlan::from_document(&project, scene.id).unwrap();
    let text = TextRasterizer::new();
    let mut render = |frame| {
        let scene = planner.evaluate(frame);
        let script = scene.layers[0].script.as_ref().unwrap();
        let output = evaluate_script_layer(script, Default::default(), &text).unwrap();
        assert_eq!(output.draws.len(), 1500);
        assert_eq!(
            output
                .buffer_ops
                .iter()
                .filter(|op| matches!(op.transfer, ScriptBufferTransfer::FilterObject(_)))
                .count(),
            1
        );
        rasterize_script_object(&output, (640, 360), &text, 0.0)
            .unwrap()
            .rgba
    };
    let first = render(0);
    assert!(first.as_chunks::<4>().0.iter().any(|p| p[3] > 0));
    assert!(first != render(15));
    assert!(first == render(0));
}

#[test]
#[ignore = "needs an AviUtl package; set AVIUTL_SAMPLES to its root"]
fn shipped_exo_custom_objects_resolve_and_emit_draws() {
    let root =
        std::env::var("AVIUTL_SAMPLES").expect("set AVIUTL_SAMPLES to the AviUtl package root");
    let root = Path::new(&root);
    let (catalog, _) = EffectCatalog::load();
    let scripts = ScriptCatalog::scan(root);

    let mut files_with_scripts = 0;
    let mut imported_items = 0;
    let mut evaluated_draws = 0;
    let mut draw_free = 0;
    let mut failures = Vec::new();
    let text = freya_nle_render::TextRasterizer::new();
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
        let imported = outcome.report.scripts + outcome.report.disabled_scripts;
        if imported == 0 {
            continue;
        }
        files_with_scripts += 1;
        imported_items += imported;
        // Only custom-object plans expose evaluation errors here, not animation effects.
        let mut document = empty_project(&file, &scene);
        document.clips = outcome.clips;
        let Ok(mut plan) = freya_nle_core::api::SceneRenderPlan::from_document(&document, scene.id)
        else {
            failures.push(format!("{}: scene missing", path.display()));
            continue;
        };
        let frame = plan.evaluate(file.header.length.max(1) / 2);
        for layer in &frame.layers {
            if let Some(script) = &layer.script {
                match freya_nle_render::evaluate_script_layer(script, Default::default(), &text) {
                    Ok(output) => {
                        if output.draws.is_empty() {
                            draw_free += 1;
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
        "files with scripts: {files_with_scripts}, imported objects and effects: {imported_items}, \
         midpoint custom objects with draws: {evaluated_draws}, draw-free: {draw_free}, \
         custom-object failures: {failures:?}"
    );
    assert!(
        failures.is_empty(),
        "custom-object evaluation: {failures:?}"
    );
    // At least one shipped custom object must produce actual draws.
    assert!(
        evaluated_draws > 0,
        "no shipped custom object produced draws (custom-object failures: {failures:?})"
    );
}
