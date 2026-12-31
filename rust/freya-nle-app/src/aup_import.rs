//! Opening an AviUtl project (`.aup`) as a Freya NLE project.
//!
//! The reader in `freya_nle_core::exo::aup` turns one binary scene into the object-file
//! model; this module drives that translation across every scene in the project and
//! assembles the result into a [`ProjectDocument`]. Placing the clips, resolving scripts
//! and reporting what could not be translated all reuse the object-file importer, so a
//! project and an object file cannot drift apart.

use crate::effect_catalog::EffectCatalog;
use crate::exo_import::{ImportPlacement, plan_import_with_scripts};
use crate::script_catalog::ScriptCatalog;
use freya_nle_core::api::{
    ClipDocument, LayerSettingDocument, ProjectDocument, ProjectSettings, SceneDocument,
};
use freya_nle_core::exo::{
    AupProject, ExoFile, MAX_PROJECT_BYTES, MAX_PROJECT_MATERIALIZED_EXTENSION_BYTES, parse_project,
};
use std::path::Path;

/// The largest project file this module reads.
pub const MAX_PROJECT_FILE_BYTES: u64 = MAX_PROJECT_BYTES as u64;

/// Reads an `.aup` file from disk.
pub fn load_project(path: &Path) -> Result<AupProject, String> {
    let bytes = crate::file_io::read_bounded(path, MAX_PROJECT_FILE_BYTES)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    parse_project(&bytes).map_err(|error| format!("{}: {error}", path.display()))
}

/// A project assembled from an `.aup` file, with what the import had to report.
pub struct PlannedProject {
    pub document: ProjectDocument,
    /// Scene the project was editing when it was saved; the window selects it.
    pub selected_scene: i32,
    /// What could not be translated, in file order.
    pub notes: Vec<String>,
}

/// Builds a whole project from the scenes and objects an `.aup` file carries.
///
/// The first scene id is 1, and clips are numbered consecutively across scenes. `defaults`
/// supplies the grid and snap settings the file does not store per scene.
pub fn plan_project(
    project: &AupProject,
    catalog: &EffectCatalog,
    scripts: Option<&ScriptCatalog>,
    defaults: crate::project_io::ProjectDefaults,
) -> Result<PlannedProject, String> {
    let scenes = scene_documents(project, defaults);
    if scenes.is_empty() {
        return Err("the project file has no scenes".to_owned());
    }
    let mut document = ProjectDocument {
        version: 3,
        settings: ProjectSettings {
            width: project.width.max(1),
            height: project.height.max(1),
            fps: project.fps().clamp(1.0, 240.0),
            sample_rate: project.audio_rate.clamp(8_000, 192_000),
            extra: Default::default(),
        },
        scenes: scenes.clone(),
        clips: Vec::new(),
        extra: Default::default(),
    };
    let mut notes = Vec::new();
    let mut next_clip_id = 1;
    let mut materialized_budget = MAX_PROJECT_MATERIALIZED_EXTENSION_BYTES;
    let sources = scene_sources(project);
    for (scene, source) in scenes.iter().zip(&sources) {
        let exo: ExoFile = project
            .to_exo_file_with_budget(
                source.map_or(0, |scene| scene.index),
                &mut materialized_budget,
            )
            .map_err(|error| format!("could not convert AviUtl project: {error}"))?;
        let outcome = plan_import_with_scripts(
            &exo,
            scene,
            &document,
            catalog,
            scripts,
            next_clip_id,
            ImportPlacement {
                maximum_layers: crate::MAX_TIMELINE_LAYERS,
                ..ImportPlacement::default()
            },
        );
        next_clip_id = outcome
            .clips
            .iter()
            .map(|clip| clip.id + 1)
            .max()
            .unwrap_or(next_clip_id);
        document.clips.extend(outcome.clips);
        notes.extend(outcome.report.notes);
    }
    assign_imported_groups(&mut document.clips);
    // AviUtl opens the scene that was being edited when the project was saved, not the
    // first one; the scene ids follow the file order, so the position is the id.
    let selected_scene = project
        .scenes()
        .iter()
        .position(|scene| scene.index == project.editing_scene)
        .map_or(1, |position| position as i32 + 1);
    Ok(PlannedProject {
        document,
        selected_scene,
        notes,
    })
}

/// ExEdit's file-local object group numbers only mean something inside one project.
/// Assign native clip group ids here so a group control's "same group" option and
/// Freya's own grouping can see the same members, just as the object-file importer
/// does after a fragment import.
fn assign_imported_groups(clips: &mut [ClipDocument]) {
    let mut next_group = clips
        .iter()
        .filter_map(|clip| clip.group)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
        .max(1);
    let mut groups = std::collections::BTreeMap::new();
    for clip in clips {
        if clip.group.is_some() {
            continue;
        }
        let Some(source) = clip.extra.get("exoGroup").and_then(|value| value.as_i64()) else {
            continue;
        };
        let mapped = *groups.entry((clip.scene_id, source)).or_insert_with(|| {
            let id = next_group;
            next_group = next_group.saturating_add(1);
            id
        });
        clip.group = Some(mapped);
    }
}

/// The scenes to build. A project written before ExEdit kept a scene table still has one
/// timeline, and its objects belong to the scene the import synthesizes.
fn scene_sources(project: &AupProject) -> Vec<Option<&freya_nle_core::exo::AupScene>> {
    if project.scenes().is_empty() {
        vec![None]
    } else {
        project.scenes().iter().map(Some).collect()
    }
}

/// Scene records without clips: the frame size comes from the scene when it states one, and
/// otherwise from the project.
fn scene_documents(
    project: &AupProject,
    defaults: crate::project_io::ProjectDefaults,
) -> Vec<SceneDocument> {
    let fps = project.fps().clamp(1.0, 240.0);
    // ExEdit keeps one BPM grid for the whole project; Freya NLE keeps it per scene, so
    // every imported scene starts with the project's grid. ExEdit's tempo is scaled by
    // 10,000 and its offset is a frame number, while Freya NLE stores beats per minute
    // and an offset in seconds.
    let (grid_mode, grid_bpm, grid_offset, grid_subdivision) = match project.bpm_grid {
        Some(grid) => (
            "BPM".to_owned(),
            (f64::from(grid.tempo) / 10_000.0).clamp(1.0, 1_000.0),
            f64::from(grid.offset) / fps,
            (grid.beat as i32).clamp(1, 128),
        ),
        None => ("Auto".to_owned(), 120.0, 0.0, 4),
    };
    scene_sources(project)
        .into_iter()
        .enumerate()
        .map(|(index, scene)| {
            let scene_name = scene.map_or_else(String::new, |scene| scene.name.clone());
            let width = scene
                .map(|scene| scene.width)
                .filter(|width| *width > 0)
                .map_or(project.width.max(1), |width| width as i32);
            let height = scene
                .map(|scene| scene.height)
                .filter(|height| *height > 0)
                .map_or(project.height.max(1), |height| height as i32);
            let length = scene
                .map(|scene| scene.length)
                .filter(|length| *length > 0)
                .unwrap_or(project.frame_count);
            let scene_index = scene.map_or(u32::MAX, |scene| scene.index);
            SceneDocument {
                id: index as i32 + 1,
                name: if scene_name.is_empty() {
                    format!("Scene {}", index + 1)
                } else {
                    scene_name
                },
                label: String::new(),
                width,
                height,
                fps,
                start: 0,
                duration: (length as i32).clamp(1, 1_000_000),
                nested_duration: 0,
                locked_layers: project
                    .layers
                    .iter()
                    .filter(|layer| layer.scene == scene_index && layer.locked)
                    .map(|layer| layer.index as i32)
                    .collect(),
                hidden_layers: project
                    .layers
                    .iter()
                    .filter(|layer| layer.scene == scene_index && layer.hidden)
                    .map(|layer| layer.index as i32)
                    .collect(),
                grid_mode: grid_mode.clone(),
                grid_bpm,
                grid_offset,
                grid_interval: 10,
                grid_subdivision,
                enable_snap: defaults.enable_snap,
                magnetic_snap_range: defaults.magnetic_snap_range,
                marks: Vec::new(),
                layer_settings: project
                    .layers
                    .iter()
                    .filter(|layer| layer.scene == scene_index && !layer.name.is_empty())
                    .map(|layer| LayerSettingDocument {
                        layer: layer.index as i32,
                        name: layer.name.clone(),
                        background: String::new(),
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        volume_percent: 100.0,
                        extra: Default::default(),
                    })
                    .collect(),
                extra: Default::default(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads the first `.aup` below the configured AviUtl package.
    fn sample_project() -> Vec<u8> {
        let root = std::env::var_os("AVIUTL_SAMPLES")
            .expect("set AVIUTL_SAMPLES to the AviUtl package root");
        let root = std::path::Path::new(&root);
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
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("aup"))
                {
                    return std::fs::read(path).expect("read sample project");
                }
            }
        }
        panic!("no .aup file found below {}", root.display());
    }

    #[test]
    fn a_project_without_scenes_still_gets_one() {
        let project = AupProject {
            width: 640,
            height: 480,
            rate: 30,
            scale: 1,
            frame_count: 100,
            ..AupProject::default()
        };
        let (catalog, _) = EffectCatalog::load();
        let planned = plan_project(
            &project,
            &catalog,
            None,
            crate::project_io::ProjectDefaults::default(),
        )
        .expect("plan");
        assert_eq!(planned.document.scenes.len(), 1);
        assert_eq!(planned.document.scenes[0].duration, 100);
        assert_eq!(planned.selected_scene, 1);
    }

    #[test]
    fn aup_object_groups_become_native_clip_groups_within_each_scene() {
        let mut clips: Vec<ClipDocument> = serde_json::from_value(serde_json::json!([
            {"id": 1, "sceneId": 1, "type": "text", "start": 0, "duration": 10, "layer": 0,
             "clipByUpperObject": false, "params": {}, "effects": [], "audioPlugins": [], "exoGroup": 7},
            {"id": 2, "sceneId": 1, "type": "text", "start": 0, "duration": 10, "layer": 0,
             "clipByUpperObject": false, "params": {}, "effects": [], "audioPlugins": [], "exoGroup": 7},
            {"id": 3, "sceneId": 1, "type": "text", "start": 0, "duration": 10, "layer": 0,
             "clipByUpperObject": false, "params": {}, "effects": [], "audioPlugins": [], "exoGroup": 8},
            {"id": 4, "sceneId": 2, "type": "text", "start": 0, "duration": 10, "layer": 0,
             "clipByUpperObject": false, "params": {}, "effects": [], "audioPlugins": [], "exoGroup": 7},
            {"id": 5, "sceneId": 1, "type": "text", "start": 0, "duration": 10, "layer": 0,
             "clipByUpperObject": false, "params": {}, "effects": [], "audioPlugins": []}
        ]))
        .expect("clip fixture");
        super::assign_imported_groups(&mut clips);
        assert_eq!(clips[0].group, clips[1].group);
        assert!(clips[0].group.is_some());
        assert_ne!(clips[0].group, clips[2].group);
        assert_ne!(clips[0].group, clips[3].group);
        assert_eq!(clips[4].group, None);
    }

    #[test]
    fn the_projects_bpm_grid_becomes_each_scene_grid() {
        let project = AupProject {
            width: 640,
            height: 480,
            rate: 60,
            scale: 1,
            frame_count: 300,
            scenes: vec![freya_nle_core::exo::AupScene {
                index: 1,
                name: "Main".to_owned(),
                width: 640,
                height: 480,
                length: 300,
            }],
            bpm_grid: Some(freya_nle_core::exo::BpmGrid {
                // ExEdit stores 128 BPM as 1,280,000 (tempo x 10,000).
                tempo: 1_280_000,
                offset: 15,
                beat: 3,
            }),
            ..AupProject::default()
        };
        let (catalog, _) = EffectCatalog::load();
        let planned = plan_project(
            &project,
            &catalog,
            None,
            crate::project_io::ProjectDefaults::default(),
        )
        .expect("plan");
        let scene = &planned.document.scenes[0];
        assert_eq!(scene.grid_mode, "BPM");
        assert_eq!(scene.grid_bpm, 128.0);
        assert_eq!(scene.grid_offset, 15.0 / 60.0);
        assert_eq!(scene.grid_subdivision, 3);
    }

    #[test]
    #[ignore = "needs an AviUtl package; set AVIUTL_SAMPLES"]
    fn a_project_opens_with_every_scene_and_clip() {
        let bytes = sample_project();
        let project = parse_project(&bytes).expect("parse");
        let (catalog, _) = EffectCatalog::load();
        let planned = plan_project(
            &project,
            &catalog,
            None,
            crate::project_io::ProjectDefaults::default(),
        )
        .expect("plan");
        assert_eq!(planned.document.scenes.len(), project.scenes().len());
        assert_eq!(
            planned.selected_scene,
            project
                .scenes()
                .iter()
                .position(|scene| scene.index == project.editing_scene)
                .map_or(1, |position| position as i32 + 1)
        );
        // The sample was saved while editing its second scene, and its grid is off.
        assert_eq!(planned.selected_scene, 2);
        assert!(
            planned
                .document
                .scenes
                .iter()
                .all(|scene| scene.grid_mode == "Auto")
        );
        let document = planned.document;
        assert_eq!(document.clips.len(), project.objects.len());
        assert!(document.clips.iter().all(|clip| clip.scene_id > 0));
        let mut ids = document
            .clips
            .iter()
            .map(|clip| clip.id)
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), document.clips.len(), "clip ids are unique");
        assert!(document.clips.iter().all(|clip| {
            document
                .scenes
                .iter()
                .any(|scene| scene.id == clip.scene_id)
        }));
    }
}
