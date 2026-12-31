//! Import check for AviUtl project files (`.aup`) against a real AviUtl installation.
//!
//! Synthetic projects cover the parser's branches, but only a project saved by AviUtl
//! proves the container, the edit handle and the binary timeline layout still agree with
//! what the format does. The check is ignored by default because it needs a package
//! outside the repository:
//!
//! ```sh
//! AVIUTL_SAMPLES=/path/to/AviUtl cargo test -p freya-nle-app --test aup_samples \
//!     -- --ignored --nocapture
//! ```
//!
//! It reads every `.aup` below the package root, converts each scene, and checks that the
//! result is internally consistent: every object keeps its placement, every effect names
//! something, and the scene header carries the project's frame size.

use freya_nle_app::effect_catalog::EffectCatalog;
use freya_nle_app::exo_import::{ImportPlacement, plan_import_with_scripts};
use freya_nle_app::script_catalog::ScriptCatalog;
use freya_nle_core::api::ProjectDocument;
use freya_nle_core::exo::{ExoFile, parse_project};
use std::path::{Path, PathBuf};

mod common;

use common::{empty_project, files_with_extension, scene_for};

/// Collects every `.aup` file below `root`.
fn project_files(root: &Path) -> Vec<PathBuf> {
    files_with_extension(root, "aup")
}

#[test]
#[ignore = "needs an AviUtl package; set AVIUTL_SAMPLES"]
fn shipped_project_files_parse_and_convert() {
    let root =
        std::env::var("AVIUTL_SAMPLES").expect("set AVIUTL_SAMPLES to the AviUtl package root");
    let files = project_files(Path::new(&root));
    assert!(!files.is_empty(), "no .aup files under {root}");

    let mut projects = 0usize;
    let mut scenes = 0usize;
    let mut objects = 0usize;
    let mut filters = 0usize;
    let mut text_clips = 0usize;
    let mut non_empty_text_clips = 0usize;
    for path in &files {
        let data = std::fs::read(path).expect("read project");
        let project = parse_project(&data).unwrap_or_else(|error| {
            panic!("{}: {error}", path.display());
        });
        projects += 1;
        assert!(
            project.width > 0 && project.height > 0,
            "{}",
            path.display()
        );
        assert!(project.fps() > 0.0, "{}", path.display());
        assert!(!project.scenes.is_empty(), "{}", path.display());
        for scene in project.scenes() {
            scenes += 1;
            let exo: ExoFile = project
                .to_exo_file(scene.index)
                .expect("convert sample project");
            let catalog = EffectCatalog::load().0;
            let scene_document = scene_for(&exo);
            let scripts = ScriptCatalog::scan(Path::new(&root));
            let outcome = plan_import_with_scripts(
                &exo,
                &scene_document,
                &empty_project(&exo, &scene_document),
                &catalog,
                Some(&scripts),
                1,
                ImportPlacement::default(),
            );
            eprintln!(
                "  import: {} clip(s) for {} object(s), {} translated, {} script(s), {} placeholder(s)",
                outcome.clips.len(),
                exo.objects.len(),
                outcome.report.translated,
                outcome.report.scripts,
                outcome.report.placeholders
            );
            for note in &outcome.report.notes {
                eprintln!("  note: {note}");
            }
            for clip in &outcome.clips {
                if clip.clip_type != "text" {
                    continue;
                }
                let text = clip
                    .effects
                    .iter()
                    .find(|effect| effect.id == "text")
                    .and_then(|effect| effect.params.get("text"))
                    .and_then(|value| value.as_str())
                    .expect("a text clip carries a text parameter");
                text_clips += 1;
                if text_clips == 1 {
                    eprintln!("  first text clip: {text:?}");
                }
                if !text.is_empty() {
                    non_empty_text_clips += 1;
                }
            }
            let document = ProjectDocument {
                clips: outcome.clips.clone(),
                ..empty_project(&exo, &scene_document)
            };
            let plan =
                freya_nle_core::api::SceneRenderPlan::from_document(&document, scene_document.id);
            assert!(plan.is_ok(), "{}: scene renders", path.display());
            assert!(exo.header.width > 0 && exo.header.height > 0);
            assert!(exo.header.length > 0);
            for object in &exo.objects {
                objects += 1;
                assert!(!object.filters.is_empty(), "{}", path.display());
                assert!(object.duration() > 0, "{}", path.display());
                for filter in &object.filters {
                    filters += 1;
                    assert!(!filter.display_name().is_empty(), "{}", path.display());
                }
            }
            eprintln!(
                "{} scene {}: {} object(s), {}x{} at {} fps",
                path.display(),
                scene.index,
                exo.objects.len(),
                exo.header.width,
                exo.header.height,
                exo.header.fps()
            );
        }
    }
    eprintln!("{projects} project(s), {scenes} scene(s), {objects} object(s), {filters} filter(s)");
    assert!(projects > 0 && scenes > 0 && objects > 0 && filters > 0);
    assert!(text_clips > 0, "no text object survived the import");
    assert!(
        non_empty_text_clips > 0,
        "no text object kept its characters"
    );
}
