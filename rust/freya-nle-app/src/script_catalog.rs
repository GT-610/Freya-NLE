//! Read-only catalog of metadata and motion scripts in an AviUtl package.

use freya_nle_core::exo::{
    ExoFilter, MAX_SCRIPT_BYTES, ScriptEntry, ScriptFile, ScriptFormat, TextEncoding,
};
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
    /// Decoded source and directory, kept for the runtimes that execute it. The classic
    /// runtimes (`.tra` motions, `.obj` custom objects) only accept classic scripts; an
    /// AviUtl2 project may run an `.anm2` entry through the same sandbox when the entry
    /// stays inside the API both formats share.
    source: Option<(PathBuf, String)>,
    format: ScriptFormat,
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
    classic_encoding: Option<TextEncoding>,
    discovery_warning: Option<String>,
}

impl ScriptCatalog {
    /// Reads the package root, its `script` directory and one level of script subdirectories.
    pub fn scan(root: &Path) -> Self {
        Self::scan_with_classic_encoding(root, None)
    }

    /// Uses the given encoding for classic scripts, or detects their encoding when unset.
    /// Directory symlinks are not followed. Discovery takes up to 4,096 items in filesystem
    /// enumeration order. Duplicate precedence (classic before ExEdit2, then sorted by
    /// filename within each directory) applies only to the discovered candidates.
    pub fn scan_with_classic_encoding(root: &Path, classic_encoding: Option<TextEncoding>) -> Self {
        let mut catalog = Self {
            classic_encoding,
            ..Self::default()
        };
        let mut discovery = Discovery::new(MAX_DIRECTORY_ITEMS);
        let script_dir = root.join("script");
        match std::fs::symlink_metadata(&script_dir) {
            Ok(metadata) if metadata.is_dir() => {
                discovery.scan(&script_dir, true);
                catalog.module_root = script_dir.canonicalize().ok();
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                discovery.record_error(&script_dir, &error);
            }
            // The script folder is optional, and directory symlinks are not followed.
            _ => {}
        }
        discovery.scan(root, false);
        catalog.discovery_warning = discovery.warning();
        if catalog.module_root.is_none() {
            catalog.module_root = root.canonicalize().ok();
        }
        // Stable sort gives classic files priority even across directories or extension case.
        discovery
            .candidates
            .sort_by_key(|candidate| candidate.2 == ScriptFormat::ExEdit2);
        let mut remaining = MAX_CATALOG_BYTES;
        for (path, kind, format) in discovery.candidates {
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
            let (file, source) =
                ScriptFile::parse_with_classic_encoding(&bytes, format, classic_encoding);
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
                    source: Some((path.parent().unwrap_or(root).to_path_buf(), source)),
                    format,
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
        if script.format != ScriptFormat::Classic {
            return None;
        }
        let entry = script.entry(Some(name), stem)?;
        let (directory, source) = script.source.as_ref()?;
        Some((entry, entry.source(source)?, directory))
    }

    /// The animation-effect entry a filter names, with its Lua body and the directory
    /// `require` resolves against. ExEdit2 `*2` scripts are excluded, as everywhere.
    pub(crate) fn animation_script(
        &self,
        filter: &ExoFilter,
    ) -> Option<(&ScriptEntry, &str, &Path)> {
        let Some(name) = filter.script_name() else {
            // ExEdit leaves `name=` empty for the animations bundled as exedit.anm; the
            // `type` field is then the zero-based index into that file's entries. The
            // Japanese ExEdit defaults are 0 震える, 4 画面外から登場, 9 弾んで登場,
            // 18 点滅, 21 リール回転, and so on; translated packages keep the order.
            let index = usize::try_from(filter.named_integer("type")?).ok()?;
            let script = self.lookup(Kind::Animation, "exedit")?;
            if script.format != ScriptFormat::Classic {
                return None;
            }
            let entry = script.file.entries.get(index)?;
            let (directory, source) = script.source.as_ref()?;
            return Some((entry, entry.source(source)?, directory));
        };
        let (entry, stem) = split_name(name);
        let script = self.lookup(Kind::Animation, stem)?;
        if script.format != ScriptFormat::Classic {
            return None;
        }
        let entry = script.entry(entry, stem)?;
        let (directory, source) = script.source.as_ref()?;
        Some((entry, entry.source(source)?, directory))
    }

    /// The custom-object entry a filter names, with its Lua body and the directory
    /// `require` resolves against. ExEdit2 `*2` scripts are excluded: they run
    /// against the ExEdit2 API, which the custom-object runtime does not carry.
    pub(crate) fn object_script(&self, filter: &ExoFilter) -> Option<(&ScriptEntry, &str, &Path)> {
        let name = filter.script_name()?;
        let (entry, stem) = split_name(name);
        let script = self.lookup(Kind::Object, stem)?;
        if script.format != ScriptFormat::Classic {
            return None;
        }
        let entry = script.entry(entry, stem)?;
        let (directory, source) = script.source.as_ref()?;
        Some((entry, entry.source(source)?, directory))
    }

    /// Finds an animation entry by the name AviUtl2 writes on an effect, without a file
    /// stem. A `.aup2` section carries only the entry name (`点滅して登場`), while a classic
    /// object file carries `entry@stem`; this scans the animation files for the name.
    pub(crate) fn animation_entry_by_name(
        &self,
        name: &str,
    ) -> Option<(&ScriptEntry, &str, &Path)> {
        let files = self.files.get(&Kind::Animation)?;
        for script in files.values() {
            let Some(index) = script.entries.get(name) else {
                continue;
            };
            let entry = script.file.entries.get(*index)?;
            let (directory, source) = script.source.as_ref()?;
            return Some((entry, entry.source(source)?, directory));
        }
        None
    }

    fn lookup(&self, kind: Kind, stem: &str) -> Option<&RegisteredScript> {
        self.files.get(&kind)?.get(&stem.to_ascii_lowercase())
    }

    pub fn file_count(&self) -> usize {
        self.files.values().map(BTreeMap::len).sum()
    }

    pub fn module_root(&self) -> Option<&Path> {
        self.module_root.as_deref()
    }

    pub fn classic_encoding(&self) -> Option<TextEncoding> {
        self.classic_encoding
    }

    pub(crate) fn discovery_warning(&self) -> Option<String> {
        self.discovery_warning.clone()
    }
}

fn split_name(name: &str) -> (Option<&str>, &str) {
    name.rsplit_once('@')
        .map_or((None, name.trim()), |(entry, stem)| {
            (Some(entry.trim()), stem.trim())
        })
}

#[derive(Default)]
struct Discovery {
    limit: usize,
    visited: usize,
    truncated: bool,
    access_errors: usize,
    first_error: Option<String>,
    candidates: Vec<(PathBuf, Kind, ScriptFormat)>,
}

impl Discovery {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    fn record_error(&mut self, path: &Path, error: &std::io::Error) {
        // Keep the report bounded even if every directory entry fails.
        self.access_errors += 1;
        self.first_error
            .get_or_insert_with(|| format!("{}: {error}", path.display()));
    }

    fn warning(&self) -> Option<String> {
        let mut reasons = Vec::new();
        if self.truncated {
            reasons.push(format!("reached the {}-item limit", self.limit));
        }
        if let Some(error) = &self.first_error {
            reasons.push(format!(
                "{} directory access error(s), first: {error}",
                self.access_errors
            ));
        }
        (!reasons.is_empty())
            .then(|| format!("ExEdit script discovery incomplete: {}", reasons.join("; ")))
    }

    fn scan(&mut self, directory: &Path, descend: bool) {
        if self.truncated {
            return;
        }
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) => {
                self.record_error(directory, &error);
                return;
            }
        };
        let mut discovered = Vec::new();
        for entry in entries {
            let entry = entry.inspect_err(|error| self.record_error(directory, error));
            // A single lookahead distinguishes exactly hitting the cap from omitting items.
            if self.visited == self.limit {
                self.truncated = true;
                break;
            }
            self.visited += 1;
            if let Ok(entry) = entry {
                discovered.push(entry);
            }
        }
        discovered.sort_by_key(std::fs::DirEntry::file_name);
        for entry in discovered {
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(error) => {
                    self.record_error(&path, &error);
                    continue;
                }
            };
            if file_type.is_dir() && descend {
                self.scan(&path, false);
            } else if file_type.is_file()
                && let Some(extension) = path.extension().and_then(|ext| ext.to_str())
                && let Some((kind, format)) = Kind::from_extension(&extension.to_ascii_lowercase())
            {
                self.candidates.push((path, kind, format));
            }
        }
    }
}

/// Builds a script catalog from the settings, for an import that wants script metadata.
///
/// The settings key `aviutlPackageRoot` holds the path to an AviUtl package — the
/// directory that contains `exedit.auf` and the `script` folder. Optionally set
/// `aviutlPackageCodePage` to 932 or 936 for the package's classic scripts. Directory
/// access errors and scan limits are reported even if no scripts were found.
pub fn catalog_from_settings(settings: &crate::settings::SettingsStore) -> Option<ScriptCatalog> {
    let root = settings
        .value("aviutlPackageRoot")
        .and_then(|value| value.as_str())
        .map(Path::new)?;
    if !root.is_absolute() {
        return None;
    }
    let classic_encoding = settings
        .value("aviutlPackageCodePage")
        .and_then(|value| value.as_i64())
        .and_then(TextEncoding::from_legacy_code_page);
    let catalog = ScriptCatalog::scan_with_classic_encoding(root, classic_encoding);
    (catalog.file_count() > 0 || catalog.discovery_warning.is_some()).then_some(catalog)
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
    fn discovery_keeps_readable_scripts_and_reports_access_errors_alongside_the_limit() {
        let package = tempfile::tempdir().unwrap();
        let root = package.path();
        fs::write(root.join("curve.tra"), "return 1").unwrap();
        // Missing directories produce deterministic read_dir errors even under elevated privileges.
        let mut discovery = Discovery::new(1);
        discovery.scan(&root.join("missing-addon"), false);
        discovery.scan(&root.join("another-addon"), false);
        discovery.scan(root, false);
        assert_eq!(discovery.candidates.len(), 1);
        assert_eq!(discovery.candidates[0].0, root.join("curve.tra"));
        let warning = discovery.warning().unwrap();
        assert!(warning.contains("2 directory access error(s)"));
        assert!(warning.contains("missing-addon"));
        assert!(!warning.contains("item limit"));

        discovery.scan(root, false);
        let warning = discovery.warning().unwrap();
        assert!(warning.contains("missing-addon"));
        assert!(warning.contains("1-item limit"));
    }

    #[test]
    fn directory_scan_reports_omissions_not_an_exact_fit() {
        let package = tempfile::tempdir().unwrap();
        let addon = package.path().join("addon");
        fs::create_dir(&addon).unwrap();
        fs::write(package.path().join("root.tra"), "return 1").unwrap();
        fs::write(addon.join("nested.tra"), "return 2").unwrap();
        let mut full = Discovery::new(3);
        full.scan(package.path(), true);
        assert_eq!(full.candidates.len(), 2);
        assert!(!full.truncated);

        let mut limited = Discovery::new(2);
        limited.scan(package.path(), true);
        assert_eq!(limited.candidates.len(), 1);
        assert_eq!(limited.candidates[0].0, package.path().join("root.tra"));
        assert!(limited.truncated);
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
