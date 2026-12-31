use crate::project_io::write_atomic;
use freya_nle_core::api::SettingsState;
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub struct SettingsStore {
    state: SettingsState,
    path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagePaths {
    pub package_root: PathBuf,
    pub effect_roots: Vec<PathBuf>,
    pub object_roots: Vec<PathBuf>,
    pub plugin_roots: Vec<PathBuf>,
}

impl SettingsStore {
    pub fn load() -> (Self, String) {
        Self::load_from(default_settings_path(), platform_default_settings())
    }

    /// Loads settings from an explicit path. The editor uses the platform
    /// path; tests and portable builds can point at their own file.
    pub fn load_from(path: PathBuf, platform_defaults: Map<String, Value>) -> (Self, String) {
        let mut store = Self {
            state: SettingsState::defaults(platform_defaults),
            path,
        };
        let bytes = match fs::read(&store.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (store, "Settings · defaults".to_owned());
            }
            Err(error) => {
                let path = store.path.display().to_string();
                return (store, format!("Settings · {path}: {error}"));
            }
        };
        match store.state.merge_json(&bytes) {
            Ok(migrated) => {
                let status = if migrated {
                    match store.save() {
                        Ok(()) => "Settings · loaded and migrated".to_owned(),
                        Err(error) => format!("Settings · migrated in memory; {error}"),
                    }
                } else {
                    "Settings · loaded".to_owned()
                };
                (store, status)
            }
            Err(error) => {
                let path = store.path.display().to_string();
                (store, format!("Settings · {path}: {error}"))
            }
        }
    }

    pub fn snapshot(&self) -> Map<String, Value> {
        self.state.snapshot()
    }

    pub fn apply(&mut self, replacement: Map<String, Value>) -> Result<(), String> {
        let previous = self.state.snapshot();
        self.state.replace(replacement);
        if let Err(error) = self.save() {
            self.state.replace(previous);
            return Err(error);
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn value(&self, key: &str) -> Option<&Value> {
        self.state.value(key)
    }

    pub fn i32_value(&self, key: &str, fallback: i32) -> i32 {
        self.state.i32_value(key, fallback)
    }

    pub fn f64_value(&self, key: &str, fallback: f64) -> f64 {
        self.state.f64_value(key, fallback)
    }

    pub fn bool_value(&self, key: &str, fallback: bool) -> bool {
        self.state.bool_value(key, fallback)
    }

    fn save(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
        }
        let bytes = self
            .state
            .persistent_json()
            .map_err(|error| error.to_string())?;
        write_atomic(&self.path, &bytes)
            .map_err(|error| format!("{}: {error}", self.path.display()))
    }
}

const APPLICATION_DIRECTORY: &str = "Freya NLE";
const LEGACY_APPLICATION_DIRECTORY: &str = "AviQtl Plus";
const PORTABLE_SETTINGS_FILE: &str = "freya_settings.json";
const LEGACY_PORTABLE_SETTINGS_FILE: &str = "aviqtl_settings.json";

fn default_settings_path() -> PathBuf {
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        let portable = directory.join(PORTABLE_SETTINGS_FILE);
        let portable_writable = fs::metadata(&portable)
            .map(|metadata| !metadata.permissions().readonly())
            .unwrap_or_else(|_| {
                fs::metadata(directory)
                    .map(|metadata| !metadata.permissions().readonly())
                    .unwrap_or(false)
            });
        if portable_writable {
            return portable;
        }
    }
    application_data_root().join("settings.json")
}

pub fn application_data_root() -> PathBuf {
    platform_data_root(APPLICATION_DIRECTORY)
}

fn legacy_application_data_root() -> PathBuf {
    platform_data_root(LEGACY_APPLICATION_DIRECTORY)
}

/// Last-resort data root when the platform user directory cannot be found.
///
/// A fixed shared path under `/tmp` lets another local user create the
/// directory first and supply settings or auto-loaded Lua plugins. Keep the
/// fallback private to this process instead: a securely created random
/// directory per run, with owner-only permissions on Unix.
fn private_fallback_data_root() -> &'static Path {
    use std::sync::OnceLock;
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let path = tempfile::Builder::new()
            .prefix("freya-nle-user-")
            .tempdir()
            .expect("create private application data directory")
            .keep();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
        }
        path
    })
}

fn platform_data_root(directory: &str) -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join(directory);
    }
    #[cfg(target_os = "windows")]
    if let Some(local_data) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local_data).join(directory);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(data) = std::env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(data).join(directory);
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join(directory);
        }
    }
    private_fallback_data_root().join(directory)
}

/// Carries settings and recovery snapshots over from the directory the
/// application used before the rename. Runs once: when the new data directory
/// already exists there is nothing left to migrate.
pub fn migrate_legacy_application_data() {
    migrate_portable_settings();
    migrate_data_directory();
}

fn migrate_portable_settings() {
    let Some(directory) = std::env::current_exe()
        .ok()
        .and_then(|executable| executable.parent().map(Path::to_path_buf))
    else {
        return;
    };
    let portable = directory.join(PORTABLE_SETTINGS_FILE);
    let legacy = directory.join(LEGACY_PORTABLE_SETTINGS_FILE);
    if portable.exists() || !legacy.exists() {
        return;
    }
    let _ = fs::rename(&legacy, &portable);
}

fn migrate_data_directory() {
    let current = application_data_root();
    let legacy = legacy_application_data_root();
    if current.exists() || !legacy.is_dir() {
        return;
    }
    let _ = copy_directory(&legacy, &current);
}

fn copy_directory(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_directory(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

pub fn package_paths() -> PackagePaths {
    let data_root = application_data_root();
    let mut effect_roots = Vec::new();
    let mut object_roots = Vec::new();
    let mut plugin_roots = Vec::new();
    let mut add_resource_root = |root: PathBuf| {
        let effect_root = root.join("effects");
        let object_root = root.join("objects");
        let plugin_root = root.join("plugins");
        if !effect_roots.contains(&effect_root) {
            effect_roots.push(effect_root);
        }
        if !object_roots.contains(&object_root) {
            object_roots.push(object_root);
        }
        if !plugin_roots.contains(&plugin_root) {
            plugin_roots.push(plugin_root);
        }
    };

    add_resource_root(data_root.clone());
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        add_resource_root(resource_root_for_executable_directory(directory));
    }
    // Compile-time source paths are for development only: keep them out of
    // release builds unless explicitly opted in, so shipped binaries never
    // probe the build machine's checkout.
    let dev_resources = cfg!(debug_assertions)
        || std::env::var("AVIQTL_DEV_RESOURCES")
            .is_ok_and(|value| !value.is_empty() && value != "0");
    if dev_resources {
        add_resource_root(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../catalog"));
        let source_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source_plugins = source_root.join("plugins");
        if !plugin_roots.contains(&source_plugins) {
            plugin_roots.push(source_plugins);
        }
    }

    PackagePaths {
        package_root: data_root.join("repos"),
        effect_roots,
        object_roots,
        plugin_roots,
    }
}

fn resource_root_for_executable_directory(directory: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        directory
            .join("../Resources")
            .canonicalize()
            .unwrap_or_else(|_| directory.to_path_buf())
    }
    #[cfg(not(target_os = "macos"))]
    {
        directory.to_path_buf()
    }
}

fn platform_default_settings() -> Map<String, Value> {
    let mut settings = Map::new();
    for (format, environment, defaults) in [
        (
            "LADSPA",
            &["LADSPA_PATH"][..],
            &["/usr/lib/ladspa", "/usr/local/lib/ladspa"][..],
        ),
        (
            "DSSI",
            &["DSSI_PATH"][..],
            &["/usr/lib/dssi", "/usr/local/lib/dssi"][..],
        ),
        (
            "LV2",
            &["LV2_PATH"][..],
            &["/usr/lib/lv2", "/usr/local/lib/lv2"][..],
        ),
        (
            "VST2",
            &["VST_PATH"][..],
            &[
                "/usr/lib/vst",
                "/usr/lib/vst2",
                "/usr/local/lib/vst",
                "/usr/local/lib/vst2",
            ][..],
        ),
        (
            "VST3",
            &["VST3_PATH"][..],
            &["/usr/lib/vst3", "/usr/local/lib/vst3"][..],
        ),
        (
            "CLAP",
            &["CLAP_PATH"][..],
            &["/usr/lib/clap", "/usr/local/lib/clap"][..],
        ),
        (
            "SF2",
            &["SF2_PATH"][..],
            &["/usr/share/soundfonts", "/usr/share/sounds/sf2"][..],
        ),
        ("SFZ", &["SFZ_PATH"][..], &["/usr/share/sounds/sfz"][..]),
        ("JSFX", &[][..], &[][..]),
    ] {
        settings.insert(
            format!("pluginPaths{format}"),
            Value::Array(
                default_plugin_paths(&format.to_ascii_lowercase(), environment, defaults)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ),
        );
    }
    settings
}

fn default_plugin_paths(format: &str, environment: &[&str], defaults: &[&str]) -> Vec<String> {
    let mut paths = Vec::new();
    let push_unique = |paths: &mut Vec<String>, path: String| {
        if !paths.contains(&path) {
            paths.push(path);
        }
    };
    for name in environment {
        if let Some(value) = std::env::var_os(name) {
            for path in std::env::split_paths(&value)
                .filter_map(|path| path.to_str().map(ToOwned::to_owned))
            {
                push_unique(&mut paths, path);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        push_unique(
            &mut paths,
            home.join(format!(".{format}"))
                .to_string_lossy()
                .into_owned(),
        );
        #[cfg(target_os = "macos")]
        if let Some(directory) = macos_audio_plugin_directory(format) {
            push_unique(
                &mut paths,
                home.join("Library/Audio/Plug-Ins")
                    .join(directory)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(directory) = macos_audio_plugin_directory(format) {
        push_unique(
            &mut paths,
            Path::new("/Library/Audio/Plug-Ins")
                .join(directory)
                .to_string_lossy()
                .into_owned(),
        );
    }
    push_unique(&mut paths, format.to_owned());
    for path in defaults {
        push_unique(&mut paths, (*path).to_owned());
    }
    paths
}

#[cfg(target_os = "macos")]
fn macos_audio_plugin_directory(format: &str) -> Option<&'static str> {
    match format {
        "lv2" => Some("LV2"),
        "vst2" => Some("VST"),
        "vst3" => Some("VST3"),
        "clap" => Some("CLAP"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn loads_migrates_and_atomically_replaces_settings() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("settings.json");
        fs::write(
            &path,
            br#"{"theme":"Light","packageRepositoryUrls":["https://example.invalid"]}"#,
        )
        .expect("fixture writes");
        let (mut store, status) = SettingsStore::load_from(path.clone(), Map::new());
        assert!(status.contains("migrated"));
        assert_eq!(store.value("theme"), Some(&json!("Light")));

        let mut replacement = store.snapshot();
        replacement.insert("backupInterval".to_owned(), json!(12));
        replacement.insert("_runtime".to_owned(), json!(true));
        store.apply(replacement).expect("settings apply");
        assert_eq!(store.i32_value("backupInterval", 0), 12);
        assert!(store.bool_value("_runtime", false));
        let saved: Value = serde_json::from_slice(&fs::read(&path).expect("settings read"))
            .expect("settings parse");
        assert!(saved.get("_runtime").is_none());

        fs::remove_file(path).expect("fixture cleanup");
    }

    #[test]
    fn missing_file_keeps_complete_defaults_without_writing() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("settings.json");
        let (store, status) = SettingsStore::load_from(path.clone(), Map::new());
        assert_eq!(status, "Settings · defaults");
        assert_eq!(store.f64_value("previewRenderScale", 0.0), 1.0);
        assert!(!path.exists());
    }
}
