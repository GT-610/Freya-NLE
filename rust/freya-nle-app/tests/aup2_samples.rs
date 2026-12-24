//! Parse check for AviUtl2 project files (`.aup2`) against real files.
//!
//! The unit tests build a project from the documented layout; this check reads projects
//! written by AviUtl2 or by a tool that mirrors it. The `aviutl2-api` package (MIT) ships
//! two `.aup2` fixtures under `tests/fixtures`; any directory of projects works.
//!
//! ```sh
//! AUP2_SAMPLES=/path/to/aviutl2-api/tests/fixtures \
//!     cargo test -p freya-nle-app --test aup2_samples -- --ignored --nocapture
//! ```

use freya_nle_app::aup2_import::plan_project;
use freya_nle_app::effect_catalog::EffectCatalog;
use freya_nle_app::script_catalog::ScriptCatalog;
use freya_nle_core::exo::parse_aup2;
use std::path::{Path, PathBuf};

fn project_files(root: &Path) -> Vec<PathBuf> {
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
                .is_some_and(|extension| extension.eq_ignore_ascii_case("aup2"))
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

#[test]
#[ignore = "needs AviUtl2 projects; set AUP2_SAMPLES"]
fn shipped_projects_parse() {
    let root = PathBuf::from(
        std::env::var("AUP2_SAMPLES").expect("set AUP2_SAMPLES to a directory of .aup2 files"),
    );
    let files = project_files(&root);
    assert!(!files.is_empty(), "no .aup2 files under {}", root.display());
    let (catalog, _) = EffectCatalog::load();
    // A real AviUtl2 package carries script.anm2; pointing AUP2_SCRIPT_ROOT at it lets the
    // import resolve the project's animation effects against the entries the package ships.
    let scripts = std::env::var_os("AUP2_SCRIPT_ROOT")
        .map(|root| ScriptCatalog::scan(std::path::Path::new(&root)));
    let mut objects = 0usize;
    let mut effects = 0usize;
    let mut clips = 0usize;
    for path in &files {
        let bytes = std::fs::read(path).expect("read project");
        let project =
            parse_aup2(&bytes).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        assert!(!project.scenes.is_empty(), "{}", path.display());
        for object in &project.objects {
            objects += 1;
            assert!(object.duration() > 0, "{}", path.display());
            assert!(!object.effects.is_empty(), "{}", path.display());
            assert!(!object.effects[0].name.is_empty(), "{}", path.display());
            for effect in &object.effects {
                effects += 1;
                assert!(!effect.name.is_empty(), "{}", path.display());
            }
        }
        let planned = plan_project(
            &project,
            &catalog,
            scripts.as_ref(),
            freya_nle_app::project_io::ProjectDefaults::default(),
        )
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        assert!(!planned.document.clips.is_empty(), "{}", path.display());
        clips += planned.document.clips.len();
        for clip in &planned.document.clips {
            assert!(clip.duration > 0, "{}", path.display());
            assert!(
                clip.clip_type != freya_nle_app::exo_import::PLACEHOLDER_ID,
                "{}",
                path.display()
            );
        }
        // The document must be one the project reader accepts: opening goes through the
        // same JSON round trip.
        let document = serde_json::to_vec(&planned.document).expect("serialize");
        freya_nle_app::project_io::ProjectSession::from_json(&document)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        // The render planner must accept the imported effects, including animation
        // scripts and control objects.
        freya_nle_core::api::SceneRenderPlan::from_document(
            &planned.document,
            planned.selected_scene,
        )
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        eprintln!(
            "{}: version {}, {} scene(s), {} object(s), {} clip(s), {} note(s)",
            path.display(),
            project.version,
            project.scenes.len(),
            project.objects.len(),
            planned.document.clips.len(),
            planned.notes.len()
        );
    }
    assert!(objects > 0 && effects > 0 && clips > 0);
    eprintln!(
        "{} project(s), {objects} object(s), {effects} effect(s), {clips} clip(s)",
        files.len()
    );
}
