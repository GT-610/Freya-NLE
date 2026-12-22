//! Corpus discovery shared by the ExEdit sample tests.
//!
//! Both `exo_samples` and `exo_raster_samples` walk the same package folders, and
//! their counts are only comparable while they walk them the same way.

use std::path::{Path, PathBuf};

/// Classic custom-object (`.obj`) and animation (`.anm`) entries of a package.
///
/// The package's `script` folder also holds binaries, helper modules and sample
/// exports, so only files one directory deep are entries — which is how ExEdit
/// itself enumerates them.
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
