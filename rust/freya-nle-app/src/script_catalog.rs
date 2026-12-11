//! Read-only catalog of metadata and motion scripts in an AviUtl package.

use freya_nle_core::exo::{ExoFilter, MAX_SCRIPT_BYTES, ScriptEntry, ScriptFile, ScriptFormat};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const MAX_CATALOG_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DIRECTORY_ITEMS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Animation,
    Object,
    Camera,
    Motion,
    Transition,
}

impl Kind {
    fn from_extension(extension: &str) -> Option<(Self, ScriptFormat)> {
        let (extension, format) = extension
            .strip_suffix('2')
            .map_or((extension, ScriptFormat::Classic), |extension| {
                (extension, ScriptFormat::ExEdit2)
            });
        let kind = match extension {
            "anm" => Self::Animation,
            "obj" => Self::Object,
            "cam" => Self::Camera,
            "tra" => Self::Motion,
            "scn" => Self::Transition,
            _ => return None,
        };
        Some((kind, format))
    }
}

#[derive(Debug)]
struct RegisteredScript {
    file: ScriptFile,
    entries: BTreeMap<String, usize>,
    motion_source: Option<(PathBuf, String)>,
}

impl RegisteredScript {
    fn entry(&self, name: Option<&str>, stem: &str) -> Option<&ScriptEntry> {
        let first = self.file.entries.first()?;
        match name {
            None => Some(first),
            // A file with one anonymous entry registers it under the file stem.
            Some(name) if first.name.is_empty() && name.eq_ignore_ascii_case(stem) => Some(first),
            Some(name) => self
                .entries
                .get(name)
                .map(|&index| &self.file.entries[index]),
        }
    }
}

/// ExEdit registers names separately by script kind; `@example.anm` and `@example.tra`
/// can coexist and must not supply metadata or code for one another.
#[derive(Debug, Default)]
pub struct ScriptCatalog {
    files: BTreeMap<Kind, BTreeMap<String, RegisteredScript>>,
    module_root: Option<PathBuf>,
}

impl ScriptCatalog {
    /// Reads the package root, its `script` directory and one level of script subdirectories.
    /// For a duplicate of the same kind and stem, prefer the classic extension and then
    /// the first candidate in directory order. Directory symlinks are not followed.
    pub fn scan(root: &Path) -> Self {
        let mut catalog = Self::default();
        let mut candidates = Vec::new();
        let mut visited = 0;
        let script_dir = root.join("script");
        if std::fs::symlink_metadata(&script_dir).is_ok_and(|metadata| metadata.is_dir()) {
            add_candidates(&script_dir, true, &mut visited, &mut candidates);
            catalog.module_root = script_dir.canonicalize().ok();
        }
        add_candidates(root, false, &mut visited, &mut candidates);
        if catalog.module_root.is_none() {
            catalog.module_root = root.canonicalize().ok();
        }
        // Stable sort gives classic files priority even across directories or extension case.
        candidates.sort_by_key(|candidate| candidate.2 == ScriptFormat::ExEdit2);
        let mut remaining = MAX_CATALOG_BYTES;
        for (path, kind, format) in candidates {
            let Some(stem) = path.file_stem().and_then(|name| name.to_str()) else {
                continue;
            };
            let stem = stem.strip_prefix('@').unwrap_or(stem).to_ascii_lowercase();
            let files = catalog.files.entry(kind).or_default();
            if stem.is_empty() || files.contains_key(&stem) {
                continue;
            }
            let Ok(bytes) =
                crate::file_io::read_bounded(&path, remaining.min(MAX_SCRIPT_BYTES as u64))
            else {
                continue;
            };
            remaining -= bytes.len() as u64;
            let (file, source) = ScriptFile::parse_with_source(&bytes, format);
            if file.entries.is_empty() {
                continue;
            }
            let mut entries = BTreeMap::new();
            for (index, entry) in file.entries.iter().enumerate() {
                entries.entry(entry.name.clone()).or_insert(index);
            }
            files.insert(
                stem,
                RegisteredScript {
                    file,
                    entries,
                    // The .exo evaluator uses the classic motion API, not ExEdit2's.
                    motion_source: (kind == Kind::Motion && format == ScriptFormat::Classic)
                        .then(|| (path.parent().unwrap_or(root).to_path_buf(), source)),
                },
            );
        }
        catalog
    }

    pub fn resolve_filter(&self, filter: &ExoFilter) -> Option<&ScriptEntry> {
        let name = filter.script_name()?;
        let kind = match filter.display_name() {
            "アニメーション効果" | "动画效果" | "動畫效果" => Kind::Animation,
            "カスタムオブジェクト" | "自定义物件" | "自訂物件" => Kind::Object,
            "カメラ効果" | "摄像机效果" => Kind::Camera,
            "シーンチェンジ" | "场景切换" => Kind::Transition,
            _ => return self.resolve(name),
        };
        let (entry, stem) = split_name(name);
        self.lookup(kind, stem)?.entry(entry, stem)
    }

    /// Resolves metadata without a known kind only when the identifier is unambiguous.
    pub fn resolve(&self, name: &str) -> Option<&ScriptEntry> {
        let (entry, stem) = split_name(name);
        let mut matches = [
            Kind::Animation,
            Kind::Object,
            Kind::Camera,
            Kind::Transition,
        ]
        .into_iter()
        .filter_map(|kind| self.lookup(kind, stem)?.entry(entry, stem));
        let matched = matches.next()?;
        matches.next().is_none().then_some(matched)
    }

    pub(crate) fn motion(&self, name: &str, stem: &str) -> Option<(&ScriptEntry, &str, &Path)> {
        let script = self.lookup(Kind::Motion, stem)?;
        let entry = script.entry(Some(name), stem)?;
        let (directory, source) = script.motion_source.as_ref()?;
        Some((entry, entry.source(source)?, directory))
    }

    fn lookup(&self, kind: Kind, stem: &str) -> Option<&RegisteredScript> {
        self.files.get(&kind)?.get(&stem.to_ascii_lowercase())
    }

    pub fn file_count(&self) -> usize {
        self.files.values().map(BTreeMap::len).sum()
    }

    pub(crate) fn module_root(&self) -> Option<&Path> {
        self.module_root.as_deref()
    }
}

fn split_name(name: &str) -> (Option<&str>, &str) {
    name.rsplit_once('@')
        .map_or((None, name.trim()), |(entry, stem)| {
            (Some(entry.trim()), stem.trim())
        })
}

fn add_candidates(
    directory: &Path,
    descend: bool,
    visited: &mut usize,
    candidates: &mut Vec<(PathBuf, Kind, ScriptFormat)>,
) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut entries: Vec<_> = entries
        .take(MAX_DIRECTORY_ITEMS.saturating_sub(*visited))
        .flatten()
        .collect();
    *visited += entries.len();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() && descend {
            add_candidates(&path, false, visited, candidates);
        } else if file_type.is_file()
            && let Some(extension) = path.extension().and_then(|ext| ext.to_str())
            && let Some((kind, format)) = Kind::from_extension(&extension.to_ascii_lowercase())
        {
            candidates.push((path, kind, format));
        }
    }
}

/// Builds a script catalog from the settings, for an import that wants script metadata.
///
/// The settings key `aviutlPackageRoot` holds the path to an AviUtl package — the
/// directory that contains `exedit.auf` and the `script` folder. `None` (unset, not a
/// directory, or a directory with no scripts) imports without metadata, which is exactly
/// what the importer did before this catalog existed.
pub fn catalog_from_settings(settings: &crate::settings::SettingsStore) -> Option<ScriptCatalog> {
    let root = settings
        .value("aviutlPackageRoot")
        .and_then(|value| value.as_str())
        .map(Path::new)?;
    if !root.is_absolute() || !root.is_dir() {
        return None;
    }
    let catalog = ScriptCatalog::scan(root);
    (catalog.file_count() > 0).then_some(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn uses_kind_and_exact_entry_to_disambiguate_a_shared_stem() {
        let package = tempfile::tempdir().unwrap();
        let script = package.path().join("script");
        fs::create_dir(&script).unwrap();
        fs::write(
            script.join("@paired.anm"),
            "@First\n--track0:Amplitude,0,100,20\n@Other\n--track0:Speed,0,10,3\n",
        )
        .unwrap();
        fs::write(
            script.join("@paired.obj"),
            "@First\n--track0:Size,0,100,20\n",
        )
        .unwrap();
        fs::write(script.join("@paired.tra"), "@Other\nreturn 23\n").unwrap();
        let catalog = ScriptCatalog::scan(package.path());
        assert_eq!(catalog.file_count(), 3);
        assert!(catalog.resolve("First@paired").is_none());
        assert!(catalog.resolve("missing@paired").is_none());
        assert!(catalog.motion("First", "paired").is_none());
        assert_eq!(catalog.motion("Other", "PAIRED").unwrap().1, "return 23\n");
        for (display, expected) in [("动画效果", "Amplitude"), ("自定义物件", "Size")] {
            let filter = ExoFilter::new([
                ("_name".into(), display.into()),
                ("name".into(), "paired".into()),
            ]);
            assert_eq!(
                catalog.resolve_filter(&filter).unwrap().tracks[0].label,
                expected
            );
        }
    }

    #[test]
    fn reads_an_explicit_package_root_from_settings() {
        use crate::settings::SettingsStore;
        use serde_json::{Map, json};
        let package = tempfile::tempdir().unwrap();
        let path = package.path().join("settings.json");
        let (settings, _) = SettingsStore::load_from(path.clone(), Map::new());
        assert!(catalog_from_settings(&settings).is_none());
        fs::write(package.path().join("test.obj"), "--track0:Amount,0,10,5\n").unwrap();
        fs::write(
            &path,
            json!({"aviutlPackageRoot": package.path()}).to_string(),
        )
        .unwrap();
        let (settings, _) = SettingsStore::load_from(path, Map::new());
        assert_eq!(
            catalog_from_settings(&settings)
                .unwrap()
                .resolve("test")
                .unwrap()
                .tracks[0]
                .label,
            "Amount"
        );
    }

    #[test]
    fn prefers_classic_and_loads_root_and_first_level_only() {
        let package = tempfile::tempdir().unwrap();
        let script = package.path().join("script");
        let folder = script.join("addon");
        fs::create_dir_all(folder.join("ignored").join("script")).unwrap();
        fs::write(
            script.join("@shake.ANM2"),
            "@regular\n--track0:New effect,0,900,9\n",
        )
        .unwrap();
        fs::write(
            folder.join("@shake.anm"),
            "@regular\n--track0:Classic effect,0,500,5\n",
        )
        .unwrap();
        fs::write(folder.join("ignored/script/hidden.tra"), "return 7\n").unwrap();
        fs::write(package.path().join("default.tra"), "return 42\n").unwrap();
        fs::write(package.path().join("only_new.tra2"), "return 7\n").unwrap();
        let catalog = ScriptCatalog::scan(package.path());
        assert_eq!(catalog.file_count(), 3);
        assert!(catalog.motion("only_new", "only_new").is_none());
        assert_eq!(
            catalog.resolve("regular@shake").unwrap().tracks[0].label,
            "Classic effect"
        );
        assert_eq!(
            catalog.motion("default", "default").unwrap().1,
            "return 42\n"
        );
    }
}
