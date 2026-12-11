//! The AviUtl script catalog: parameter metadata for ExEdit script entries.
//!
//! ExEdit resolves a script-backed object or filter by two names. An object file stores the
//! script's file stem in `name=` (`uf_easing` for `@uf_easing.anm`), and a filter or motion
//! stores `entry@file` (`设定@uf_easing`) or `value@entry@file` (an easing label inside a
//! trackbar motion). The file stem is the entry's *identity*; the part before `@` names the
//! *entry* inside that file, because one script file can define many `@entry` blocks.
//!
//! The `.exo` importer preserves those names on every placeholder it cannot translate, but
//! a placeholder whose parameters read `track0` tells the user nothing. This module reads
//! the script files themselves — the same files AviUtl loads from its `script` folder — and
//! hands the importer each entry's parameter model: labels, ranges, defaults, and units.
//!
//! This is a read-only compatibility path. Nothing here writes AviUtl-side formats.

use freya_nle_core::exo::{ScriptFile, TextEncoding};
use std::collections::BTreeMap;
use std::path::Path;

/// Largest script file this catalog reads (bytes), the same cap as the core parser.
const MAX_SCRIPT_FILE_BYTES: u64 = freya_nle_core::exo::MAX_SCRIPT_BYTES as u64;

/// Directory names AviUtl searches for scripts: the package root's `script` folder and one
/// level below it (`exedit.txt`: "scriptフォルダ(及び一つ下のフォルダ)").
const SCRIPT_FOLDER: &str = "script";

/// Parameter metadata for the script entries one AviUtl package provides.
#[derive(Debug, Default)]
pub struct ScriptCatalog {
    /// File stem (`uf_easing`) → the file's position in `files_by_entry`, then each
    /// entry's position within it, keyed by entry name. A file without `@` lines registers
    /// one anonymous entry under the empty name.
    files: BTreeMap<String, BTreeMap<String, (usize, usize)>>,
    /// File stem → its first entry, so a bare `name=<stem>` resolves to the entry the file
    /// registered under, in file order rather than map order.
    first_entries: BTreeMap<String, (usize, usize)>,
    /// Every parsed script file, in read order.
    entries: Vec<ScriptFile>,
    /// Decoded source text per parsed file, in the same order as `entries`. Motion
    /// evaluation compiles the entry out of this text; the parsed `ScriptFile` holds its
    /// parameters but not its code.
    sources: Vec<String>,
    /// The AviUtl package's `script` folder, captured at scan time for `require`.
    script_path: Option<String>,
}

impl ScriptCatalog {
    /// Scans an AviUtl package root — the directory holding `exedit.auf` — for script files.
    ///
    /// The classic extensions are `.anm`, `.obj`, `.cam`, `.tra`, `.scn`; ExEdit2 uses the
    /// same names with a `2` suffix. Both are accepted, classic first, because a package
    /// that ships both registers the classic one under the bare stem.
    pub fn scan(root: &Path) -> Self {
        let mut catalog = Self::default();
        catalog.scan_directory(&root.join(SCRIPT_FOLDER));
        // The stock pack also ships exedit.anm/exedit.obj at the package root; those define
        // the built-in animation effects and custom objects every install has.
        catalog.scan_directory(root);
        if root.join(SCRIPT_FOLDER).is_dir() {
            catalog.script_path = root.join(SCRIPT_FOLDER).to_str().map(str::to_owned);
        }
        catalog
    }

    fn scan_directory(&mut self, directory: &Path) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        // `read_dir` yields no order, and a stem is registered by whichever file comes
        // first. Collecting and sorting puts classic extensions before their `*2`
        // counterparts, so an AviUtl package that ships both registers the classic one —
        // matching which one a stock install loads.
        let mut files = entries
            .flatten()
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        files.sort();
        for path in files {
            if path.is_dir() {
                // One level below the script folder is the documented search path.
                if directory.ends_with(SCRIPT_FOLDER) {
                    self.scan_directory(&path);
                }
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            // AviUtl registers `@name.ext` files under the name after `@`; the extension
            // picks the kind (animation, object, camera, transition, scene change).
            let (stem, extension) = match name.rsplit_once('.') {
                Some((stem, extension)) => (stem, extension.to_ascii_lowercase()),
                None => continue,
            };
            let _kind = match extension.as_str() {
                "anm" | "obj" | "cam" | "tra" | "scn" => ExtensionKind::Classic,
                "anm2" | "obj2" | "cam2" | "tra2" | "scn2" => ExtensionKind::ExEdit2,
                _ => continue,
            };
            let stem = stem.strip_prefix('@').unwrap_or(stem);
            if stem.is_empty() {
                continue;
            }
            // First registration wins, matching AviUtl's own behaviour (exedit.txt:
            // same-named script files are refused); the sort above makes that the
            // classic file when a package ships both kinds.
            if self.files.contains_key(stem) {
                continue;
            }
            let Ok(bytes) = crate::file_io::read_bounded(&path, MAX_SCRIPT_FILE_BYTES) else {
                continue;
            };
            let file = ScriptFile::parse(&bytes);
            if file.entries.is_empty() {
                continue;
            }
            let source = file.encoding.decode(&bytes);
            let file_index = self.entries.len();
            let mut by_name = BTreeMap::new();
            for (index, entry) in file.entries.iter().enumerate() {
                // Later duplicates of one entry name keep the first, the way AviUtl's
                // own registration does.
                by_name
                    .entry(entry.name.clone())
                    .or_insert((file_index, index));
            }
            self.first_entries.insert(stem.to_owned(), (file_index, 0));
            self.files.insert(stem.to_owned(), by_name);
            self.entries.push(file);
            self.sources.push(source);
        }
    }

    /// The decoded source text of the file a script name resolved into, for motion
    /// evaluation. Returns `None` when the name does not resolve to a registered file.
    pub fn source_of(&self, script_name: &str) -> Option<&str> {
        let (file_index, _) = self.locate(script_name)?;
        self.sources.get(file_index).map(String::as_str)
    }

    /// Resolves the script names an object file carries to one entry's parameters.
    ///
    /// `name=uf_easing` is a file stem (the entry is the file's first, or its anonymous
    /// one); `name=设定@uf_easing` is entry `设定` of file `uf_easing`; a trackbar motion
    /// label `值@条目@脚本` carries the same entry and file after its value part, so the
    /// name is split from the right: the last `@` segment is the file, the middle one the
    /// entry, and anything before it is value data this method drops.
    pub fn resolve(&self, script_name: &str) -> Option<&freya_nle_core::exo::ScriptEntry> {
        let (file_index, entry_index) = self.locate(script_name)?;
        self.entries.get(file_index)?.entries.get(entry_index)
    }

    /// The `(file, entry)` pair a script name resolves to.
    fn locate(&self, script_name: &str) -> Option<(usize, usize)> {
        let mut parts = script_name.rsplit('@');
        let stem = parts.next()?.trim();
        let entry_name = parts.next().map(str::trim).unwrap_or_default();
        if stem.is_empty() {
            return None;
        }
        // `name=<stem>` is the file's own registration: its anonymous entry when the file
        // has no `@` lines, otherwise its first, in file order. `name=entry@stem` names
        // the entry; a mismatch means the pack was edited after the object file was
        // written, and the first entry is the closest thing the catalog still has.
        if entry_name.is_empty() {
            self.first_entries.get(stem).copied()
        } else {
            self.files
                .get(stem)?
                .get(entry_name)
                .copied()
                .or_else(|| self.first_entries.get(stem).copied())
        }
    }

    /// Number of distinct script files registered, for tests and status messages.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// The AviUtl `script` folder the catalog scanned, for `require` inside motion
    /// evaluation. `None` when the package had no `script` folder.
    pub fn script_path(&self) -> Option<&str> {
        self.script_path.as_deref()
    }

    /// Encoding of one registered file, for round-trip checks in tests.
    pub fn encoding_of(&self, stem: &str) -> Option<TextEncoding> {
        let (file_index, _) = self.first_entries.get(stem)?;
        self.entries.get(*file_index).map(|file| file.encoding)
    }
}

enum ExtensionKind {
    Classic,
    ExEdit2,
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
    if !root.is_dir() {
        return None;
    }
    let catalog = ScriptCatalog::scan(root);
    (catalog.file_count() > 0).then_some(catalog)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(dir: &Path, name: &str, body: &str) {
        fs::write(dir.join(name), body).unwrap();
    }

    fn temp_package() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let unique =
            SEQUENCE.fetch_add(1, Ordering::Relaxed) + std::process::id() as u64 * 1_000_000;
        let dir = std::env::temp_dir().join(format!("freya-script-catalog-{unique}"));
        fs::create_dir_all(dir.join("script").join("[pack]")).unwrap();
        dir
    }

    #[test]
    fn resolves_stem_entry_and_motion_names() {
        let package = temp_package();
        write(
            &package.join("script"),
            "@uf_easing.anm",
            "@设定\r\n--track0:E序号,1,99999999,1,1\r\n--check0:结合,0\r\nobj.ox=0\r\n@其他\r\n--track0:值,0,1,0\r\n",
        );
        // The classic multi-entry file plus a standalone object script.
        write(
            &package.join("script").join("[pack]"),
            "@多边形.obj",
            "@多边形\r\n--track0:顶点,2,16,8,1\r\nobj.oy=0\r\n",
        );
        let catalog = ScriptCatalog::scan(&package);
        assert_eq!(catalog.file_count(), 2);

        // name=uf_easing -> the file's first entry.
        let entry = catalog.resolve("uf_easing").unwrap();
        assert_eq!(entry.name, "设定");
        assert_eq!(entry.tracks[0].label, "E序号");

        // name=设定@uf_easing -> entry 设定 of file uf_easing.
        let entry = catalog.resolve("设定@uf_easing").unwrap();
        assert_eq!(entry.tracks[0].max, 99_999_999.0);
        assert!(!entry.checks[0].default);

        // A motion label 值@条目@脚本 resolves the entry within the named file.
        let entry = catalog.resolve("普通@其他@uf_easing").unwrap();
        assert_eq!(entry.tracks[0].default, 0.0);
        // The file named in the label does not exist: no resolution, which the caller
        // reports to the user as a missing script.
        assert!(catalog.resolve("普通@easing_普通@nosuch").is_none());
        let entry = catalog.resolve("其他@uf_easing").unwrap();
        assert_eq!(entry.tracks[0].default, 0.0);

        // A nested folder's script registers under its stem.
        let entry = catalog.resolve("多边形@多边形").unwrap();
        assert_eq!(entry.tracks[0].label, "顶点");
        fs::remove_dir_all(&package).unwrap();
    }

    #[test]
    fn classic_wins_over_the_same_stem_exedit2_file() {
        let package = temp_package();
        write(
            &package.join("script"),
            "@抖动.anm",
            "@震える\r\n--track0:振幅,0,500,5\r\n",
        );
        write(
            &package.join("script"),
            "@抖动.anm2",
            "@震える\r\n--track0:振幅2,0,900,9\r\n",
        );
        let catalog = ScriptCatalog::scan(&package);
        assert_eq!(catalog.file_count(), 1);
        let entry = catalog.resolve("震える@抖动").unwrap();
        assert_eq!(entry.tracks[0].label, "振幅");
        fs::remove_dir_all(&package).unwrap();
    }

    #[test]
    fn reads_the_package_root_files_too() {
        // exedit.anm at the root defines the stock animation effects.
        let package = temp_package();
        write(
            &package,
            "exedit.anm",
            "@震える\r\n--track0:振幅,0,500,5\r\n",
        );
        write(&package, "exedit.txt", "not a script");
        let catalog = ScriptCatalog::scan(&package);
        let entry = catalog.resolve("震える@exedit").unwrap();
        assert_eq!(entry.tracks[0].default, 5.0);
        fs::remove_dir_all(&package).unwrap();
    }

    #[test]
    fn a_missing_script_resolves_to_none() {
        let package = temp_package();
        let catalog = ScriptCatalog::scan(&package);
        assert!(catalog.resolve("nosuch").is_none());
        assert!(catalog.resolve("nosuch@entry").is_none());
        fs::remove_dir_all(&package).unwrap();
    }
}
