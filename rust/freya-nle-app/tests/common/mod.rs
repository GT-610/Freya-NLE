//! Corpus discovery shared by the ExEdit sample tests.
//!
//! Both `exo_samples` and `exo_raster_samples` walk the same package folders, and
//! their counts are only comparable while they walk them the same way.

use std::path::{Path, PathBuf};

use freya_nle_core::api::{ProjectDocument, ProjectSettings, SceneDocument};
use freya_nle_core::exo::ExoFile;

/// Classic custom-object (`.obj`) and animation (`.anm`) entries of a package.
///
/// The package's `script` folder also holds binaries, helper modules and sample
/// exports, so only files one directory deep are entries — which is how ExEdit
/// itself enumerates them.
#[allow(dead_code)]
pub fn script_files(root: &Path) -> Vec<PathBuf> {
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

/// Collects files with `extension` below `root` in a deterministic order.
#[allow(dead_code)]
pub fn files_with_extension(root: &Path, extension: &str) -> Vec<PathBuf> {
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
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(extension))
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

#[allow(dead_code)]
pub fn scene_for(file: &ExoFile) -> SceneDocument {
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

#[allow(dead_code)]
pub fn empty_project(file: &ExoFile, scene: &SceneDocument) -> ProjectDocument {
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
