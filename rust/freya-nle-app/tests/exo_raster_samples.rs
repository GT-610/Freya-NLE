//! Raster smoke check against a real AviUtl installation.
//!
//! `exo_samples` proves the corpus evaluates; this test proves the pictures the
//! evaluator describes can actually be rasterized. The two steps fail
//! independently: a script can produce a perfectly good draw list that the
//! renderer then refuses (a `obj.drawpoly` with depth, a canvas beyond the
//! safety limits), and only a whole-corpus run shows how large that gap is.
//!
//! It is ignored by default because it needs an AviUtl package outside the
//! repository:
//!
//! ```sh
//! AVIUTL_SAMPLES=/path/to/AviUtl cargo test -p freya-nle-app --test exo_raster_samples \
//!     -- --ignored --nocapture
//! ```
//!
//! The report names every refusal reason. Failures must stay inside the known
//! set below; a new reason means the renderer lost ground and the test fails.

use freya_nle_app::exo_import::compose_dialog;
use freya_nle_app::script_catalog::ScriptCatalog;
use freya_nle_core::exo::{
    ExoFilter, ScriptDrawContext, ScriptFile, ScriptFormat, evaluate_script_animation_with_size,
    evaluate_script_draw,
};
use freya_nle_render::{TextRasterizer, rasterize_script_object};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Refusals this corpus is known to hit. Each is a deliberate limit or a
/// documented gap, not a crash.
const KNOWN_REFUSALS: [&str; 4] = [
    // Faces with a z coordinate need the camera and perspective texture
    // mapping the 2D rasterizer does not have.
    "obj.drawpoly requires a flat convex solid or an affine texture mapping at zero depth",
    // A script asked for buffers that do not fit the per-object budget.
    "script buffers exceed the raster byte limit",
    // A script produced a transform or canvas that is not a finite rectangle.
    "script canvas dimensions are invalid or exceed the raster limit",
    // `obj.load("framebuffer")` needs a composited scene, which this smoke
    // check does not supply; the preview and bake paths pass one.
    "script frame buffer: no scene composite was supplied",
];

#[test]
#[ignore = "needs an AviUtl package; set AVIUTL_SAMPLES to its root"]
fn corpus_scripts_rasterize_their_draw_lists() {
    let root =
        std::env::var("AVIUTL_SAMPLES").expect("set AVIUTL_SAMPLES to the AviUtl package root");
    let root = Path::new(&root);
    let catalog = ScriptCatalog::scan(root);

    let mut rasterized = 0usize;
    let mut refusals: BTreeMap<String, usize> = BTreeMap::new();
    let mut first_refusal: BTreeMap<String, PathBuf> = BTreeMap::new();
    let text = TextRasterizer::new();
    let silence = std::sync::Arc::new(
        freya_nle_core::exo::ScriptAudio::from_stereo(48_000, &[0.0; 3200]).expect("silence"),
    );

    for path in script_files(root) {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let (file, source) = ScriptFile::parse_with_source(&bytes, ScriptFormat::Classic);
        let directory = path.parent().map(Path::to_path_buf);
        let animation = path.extension().is_some_and(|ext| ext == "anm");
        for entry in &file.entries {
            let Some(body) = entry.source(&source) else {
                continue;
            };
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
            let filter = ExoFilter::new([("_name".to_owned(), "カスタムオブジェクト".to_owned())]);
            let dialog = compose_dialog(entry, &filter);
            let base = freya_nle_core::exo::ScriptBaseValues {
                zoom: 100.0,
                alpha: 1.0,
                ..Default::default()
            };
            let context = ScriptDrawContext {
                options: Default::default(),
                saving: false,
                base: Some(&base),
                camera: None,
                pixels: None,
                script_name: entry.name.clone(),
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
                screen: (320, 180),
                layer: 1,
                object_id: 1,
            };
            let budget = freya_nle_core::exo::ScriptDrawBudget::new(4_000_000);
            assert!(budget.supply_audio(silence.clone()));
            let output = if animation {
                evaluate_script_animation_with_size(body, &context, &budget, (0, 0))
            } else {
                evaluate_script_draw(body, &context, &budget)
            };
            let Ok(output) = output else {
                // Evaluation failures belong to `exo_samples`.
                continue;
            };
            if output.draws.is_empty() && output.buffer_ops.is_empty() {
                continue;
            }
            match rasterize_script_object(&output, (320, 180), &text, 0.0) {
                Ok(_) => rasterized += 1,
                Err(error) => {
                    let reason = error.to_string();
                    *refusals.entry(reason.clone()).or_default() += 1;
                    first_refusal.entry(reason).or_insert(path.clone());
                }
            }
        }
    }

    for (reason, count) in &refusals {
        eprintln!(
            "refused {count}: {reason} (first: {})",
            first_refusal
                .get(reason)
                .map(|path| path.display().to_string())
                .unwrap_or_default()
        );
    }
    eprintln!("rasterized {rasterized} script outputs");
    assert!(
        rasterized > 150,
        "only {rasterized} script outputs rasterized"
    );
    for reason in refusals.keys() {
        assert!(
            KNOWN_REFUSALS.iter().any(|known| reason.starts_with(known)),
            "unexpected refusal: {reason}"
        );
    }
}

/// The package's script folders also hold binaries, helper modules and sample
/// exports, so only classic entries one directory deep are entries.
fn script_files(root: &Path) -> Vec<PathBuf> {
    let mut scripts = Vec::new();
    let directory = root.join("script");
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return scripts;
    };
    let wanted = |path: &Path| {
        path.extension()
            .is_some_and(|ext| ext == "obj" || ext == "anm")
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            if let Ok(inner) = std::fs::read_dir(&path) {
                scripts.extend(
                    inner
                        .flatten()
                        .map(|file| file.path())
                        .filter(|p| wanted(p)),
                );
            }
        } else if wanted(&path) {
            scripts.push(path);
        }
    }
    scripts.sort();
    scripts
}
