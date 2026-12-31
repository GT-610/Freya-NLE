//! Framework-neutral application state shared by desktop frontends.

pub mod audio_plugin;
pub mod aup2_import;
pub mod aup_import;
pub mod backup;
pub mod clip_insert;
pub mod easing;
pub mod effect_catalog;
pub mod effect_selection;
pub mod exo_import;
/// The localized ExEdit name tables. They live in `freya-nle-core`, which the script
/// runtime reads too; the alias keeps this crate's public path unchanged.
pub use freya_nle_core::exo::mapping as exo_mapping;
mod file_io;
pub mod fragment;
pub mod lifecycle;
pub mod media_bin;
pub mod media_import;
pub mod missing_media;
pub mod mod_host;
pub mod object_settings;
pub mod package_manager;
pub mod preset_store;
pub mod project_io;
pub mod recovery;
pub mod script_catalog;
pub mod selection;
pub mod selection_edit;
pub mod settings;
pub mod status;
pub mod timeline_interaction;
pub mod transport;
pub mod workspace;

pub use freya_nle_core::api::{
    MAX_LAYER_OFFSET, MAX_LAYER_VOLUME_PERCENT, MAX_TIMELINE_LAYER, MAX_TIMELINE_LAYERS,
    ProjectDocument, TrimEdge, plan_clip_roll, plan_clip_slide,
};
pub use lifecycle::{LifecycleStep, SaveDecision};
pub use project_io::{PROJECT_EXTENSION, ProjectDefaults, ProjectSession};
pub use recovery::RecoveryEntry;
pub use workspace::{LayerSettingsInput, ProjectSettingsInput, SceneSettingsInput, WorkspaceModel};

use backup::{
    BackupProject, BackupStore, DEFAULT_BACKUP_HISTORY_LIMIT, DEFAULT_BACKUP_TOTAL_LIMIT_MB,
};
use lifecycle::{LifecycleContinuation, PendingLifecycle};
use recovery::{
    DEFAULT_BACKUP_INTERVAL, RecoveryOperation, RecoveryStore, RecoveryWrite, generate_recovery_id,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Snapshot used by a UI tab strip without exposing the mutable project model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTab {
    pub name: String,
    pub dirty: bool,
}

/// The timeline viewport and zoom a project was last shown with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimelineViewState {
    pub pixels_per_frame: f32,
    pub viewport_x: f32,
    pub viewport_y: f32,
}

impl Default for TimelineViewState {
    fn default() -> Self {
        Self {
            pixels_per_frame: 1.0,
            viewport_x: 0.0,
            viewport_y: 0.0,
        }
    }
}

/// Project/window lifecycle state that does not depend on a GUI framework.
pub struct ApplicationModel {
    projects: Vec<ProjectEntry>,
    current_project: Option<usize>,
    next_project_instance_id: u64,
    next_untitled_number: u32,
    pending_lifecycle: Option<PendingLifecycle>,
    recovery_store: RecoveryStore,
    recovery_interval: Duration,
    auto_backup_enabled: bool,
    undo_limit: usize,
    suppressed_recovery_ids: HashSet<String>,
    recovery_errors: Vec<String>,
    backup_store: BackupStore,
    backup_limit: usize,
    backup_total_limit_bytes: u64,
    backup_enabled: bool,
    backup_errors: Vec<String>,
}

struct ProjectEntry {
    instance_id: u64,
    workspace: WorkspaceModel,
    untitled_name: String,
    recovery: ProjectRecoveryState,
    timeline_view: TimelineViewState,
}

struct ProjectRecoveryState {
    id: String,
    original_project_url: Option<String>,
    display_name: Option<String>,
    claimed_id: Option<String>,
    last_backup: Instant,
}

impl ProjectRecoveryState {
    fn new() -> Self {
        Self {
            id: generate_recovery_id(),
            original_project_url: None,
            display_name: None,
            claimed_id: None,
            last_backup: Instant::now(),
        }
    }

    fn recovered(entry: &RecoveryEntry, display_name: String) -> Self {
        Self {
            id: if freya_nle_core::api::recovery_id_is_valid(&entry.id) {
                entry.id.clone()
            } else {
                generate_recovery_id()
            },
            original_project_url: Some(entry.original_project_url.clone()),
            display_name: Some(display_name),
            claimed_id: Some(entry.id.clone()),
            last_backup: Instant::now(),
        }
    }
}

impl Default for ApplicationModel {
    fn default() -> Self {
        let (recovery_store, backup_store) = {
            #[cfg(test)]
            {
                let root = std::env::temp_dir().join(format!(
                    "freya-nle-app-model-test-{}",
                    generate_recovery_id()
                ));
                (
                    RecoveryStore::with_root(root.clone()),
                    BackupStore::with_root(root.join("backups")),
                )
            }
            #[cfg(not(test))]
            {
                (RecoveryStore::new(), BackupStore::new())
            }
        };
        Self {
            projects: Vec::new(),
            current_project: None,
            next_project_instance_id: 1,
            next_untitled_number: 1,
            pending_lifecycle: None,
            recovery_store,
            recovery_interval: DEFAULT_BACKUP_INTERVAL,
            auto_backup_enabled: true,
            undo_limit: 32,
            suppressed_recovery_ids: HashSet::new(),
            recovery_errors: Vec::new(),
            backup_store,
            backup_limit: DEFAULT_BACKUP_HISTORY_LIMIT,
            backup_total_limit_bytes: DEFAULT_BACKUP_TOTAL_LIMIT_MB * 1024 * 1024,
            backup_enabled: true,
            backup_errors: Vec::new(),
        }
    }
}

impl ApplicationModel {
    #[cfg(test)]
    fn with_recovery_root(root: PathBuf) -> Self {
        Self {
            projects: Vec::new(),
            current_project: None,
            next_project_instance_id: 1,
            next_untitled_number: 1,
            pending_lifecycle: None,
            backup_store: BackupStore::with_root(root.join("backups")),
            recovery_store: RecoveryStore::with_root(root),
            recovery_interval: DEFAULT_BACKUP_INTERVAL,
            auto_backup_enabled: true,
            undo_limit: 32,
            suppressed_recovery_ids: HashSet::new(),
            recovery_errors: Vec::new(),
            backup_limit: DEFAULT_BACKUP_HISTORY_LIMIT,
            backup_total_limit_bytes: DEFAULT_BACKUP_TOTAL_LIMIT_MB * 1024 * 1024,
            backup_enabled: true,
            backup_errors: Vec::new(),
        }
    }

    pub fn launcher_visible(&self) -> bool {
        self.projects.is_empty()
    }

    pub fn current_project_index(&self) -> Option<usize> {
        self.current_project
    }

    pub fn current_project_instance_id(&self) -> Option<u64> {
        self.current_project
            .and_then(|index| self.projects.get(index))
            .map(|project| project.instance_id)
    }

    pub fn lifecycle_pending(&self) -> bool {
        self.pending_lifecycle.is_some()
    }

    pub fn recovery_entries(&self) -> Vec<RecoveryEntry> {
        let claimed = self
            .projects
            .iter()
            .flat_map(|project| {
                [
                    Some(project.recovery.id.as_str()),
                    project.recovery.claimed_id.as_deref(),
                ]
            })
            .flatten()
            .collect::<HashSet<_>>();
        self.recovery_store
            .entries()
            .into_iter()
            .filter(|entry| {
                !claimed.contains(entry.id.as_str())
                    && !self.suppressed_recovery_ids.contains(&entry.id)
            })
            .collect()
    }

    pub fn recover_project(&mut self, id: &str) -> Result<usize, String> {
        if self.suppressed_recovery_ids.contains(id)
            || self.projects.iter().any(|project| {
                project.recovery.claimed_id.as_deref() == Some(id) || project.recovery.id == id
            })
        {
            return Err("the recovery snapshot is already in use".to_owned());
        }
        let entry = self
            .recovery_store
            .entries()
            .into_iter()
            .find(|entry| entry.id == id)
            .ok_or_else(|| "the recovery snapshot is unavailable".to_owned())?;
        let snapshot_path = entry
            .snapshot_path
            .as_deref()
            .filter(|_| entry.is_valid())
            .ok_or_else(|| {
                entry
                    .error
                    .clone()
                    .unwrap_or_else(|| "the recovery snapshot is unavailable".to_owned())
            })?;
        let project = ProjectSession::load_recovery(snapshot_path, &entry.original_project_url)?;
        let recovered_name = if entry.display_name.is_empty() {
            "Recovered project".to_owned()
        } else {
            format!("Recovered - {}", entry.display_name)
        };
        let index = self.add_project_session(project);
        self.projects[index].untitled_name = recovered_name.clone();
        self.projects[index].recovery = ProjectRecoveryState::recovered(&entry, recovered_name);
        Ok(index)
    }

    pub fn discard_recovery(&mut self, id: &str) -> Result<(), String> {
        self.recovery_store.request_remove(id)?;
        self.suppressed_recovery_ids.insert(id.to_owned());
        Ok(())
    }

    pub fn set_recovery_interval(&mut self, interval: Duration) {
        self.recovery_interval = interval.max(Duration::from_secs(1));
        for project in &mut self.projects {
            project.recovery.last_backup = Instant::now();
        }
    }

    pub fn set_auto_backup_enabled(&mut self, enabled: bool) {
        if self.auto_backup_enabled == enabled {
            return;
        }
        self.auto_backup_enabled = enabled;
        if enabled {
            for project in &mut self.projects {
                project.recovery.last_backup = Instant::now();
            }
        } else {
            self.clear_all_recoveries();
        }
    }

    pub fn set_undo_limit(&mut self, limit: usize) {
        self.undo_limit = limit.max(1);
        for project in &mut self.projects {
            project.workspace.set_undo_limit(self.undo_limit);
        }
    }

    pub fn update_recovery(&mut self) -> Vec<String> {
        let mut errors = std::mem::take(&mut self.recovery_errors);
        if self.auto_backup_enabled {
            let now = Instant::now();
            let due = self
                .projects
                .iter()
                .enumerate()
                .filter_map(|(index, project)| {
                    (project.workspace.project().dirty
                        && now.duration_since(project.recovery.last_backup)
                            >= self.recovery_interval)
                        .then_some(index)
                })
                .collect::<Vec<_>>();
            for index in due {
                if let Err(error) = self.request_recovery_backup(index) {
                    errors.push(format!(
                        "Could not queue project recovery snapshot: {error}"
                    ));
                }
            }
        }

        for event in self.recovery_store.poll() {
            if event.operation == RecoveryOperation::Remove {
                self.suppressed_recovery_ids.remove(&event.id);
            }
            if let Err(error) = event.result {
                errors.push(error);
            }
        }
        errors
    }

    pub fn request_recovery_backup(&mut self, index: usize) -> Result<bool, String> {
        let Some(project) = self.projects.get_mut(index) else {
            return Err("project index is out of range".to_owned());
        };
        if !project.workspace.project().dirty {
            return Ok(false);
        }
        project.recovery.last_backup = Instant::now();
        let snapshot = project.workspace.project().snapshot_bytes()?;
        let original_project_url = project
            .recovery
            .original_project_url
            .clone()
            .unwrap_or_else(|| {
                project
                    .workspace
                    .project()
                    .path
                    .as_deref()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        let display_name = project.recovery.display_name.clone().unwrap_or_else(|| {
            project
                .workspace
                .project()
                .path
                .as_deref()
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| project.untitled_name.clone())
        });
        self.recovery_store.request_write(RecoveryWrite {
            id: project.recovery.id.clone(),
            original_project_url,
            display_name,
            snapshot,
        })?;
        Ok(true)
    }

    pub fn create_project(&mut self, defaults: ProjectDefaults) -> usize {
        self.add_project_session(ProjectSession::blank_with(defaults))
    }

    pub fn add_project_session(&mut self, project: ProjectSession) -> usize {
        let untitled_name = format!("Untitled {}", self.next_untitled_number);
        self.next_untitled_number += 1;
        self.add_project_entry(project, untitled_name)
    }

    fn add_project_entry(&mut self, project: ProjectSession, untitled_name: String) -> usize {
        let index = self.projects.len();
        let instance_id = self.allocate_project_instance_id();
        let mut workspace = WorkspaceModel::new(project);
        workspace.set_undo_limit(self.undo_limit);
        self.projects.push(ProjectEntry {
            instance_id,
            workspace,
            untitled_name,
            recovery: ProjectRecoveryState::new(),
            timeline_view: TimelineViewState::default(),
        });
        self.current_project = Some(index);
        index
    }

    pub fn open_project(&mut self, path: &Path) -> Result<usize, String> {
        let project = ProjectSession::load(path)?;
        if let Some(index) = self.current_project
            && self.projects[index].workspace.project().path.is_none()
            && !self.projects[index].workspace.project().dirty
        {
            self.clear_project_recovery(index);
            let mut workspace = WorkspaceModel::new(project);
            workspace.set_undo_limit(self.undo_limit);
            self.projects[index].instance_id = self.allocate_project_instance_id();
            self.projects[index].workspace = workspace;
            self.projects[index].timeline_view = TimelineViewState::default();
            return Ok(index);
        }
        Ok(self.add_project_session(project))
    }

    pub fn select_project(&mut self, index: usize) -> bool {
        // A prompt in flight (save confirmation, save path) belongs to the
        // project it was raised for, so a tab click has to wait instead of
        // moving the current project under it.
        if self.pending_lifecycle.is_some() || index >= self.projects.len() {
            return false;
        }
        if let Some(workspace) = self.current_workspace_mut() {
            workspace.finish_continuous_edit();
        }
        self.current_project = Some(index);
        true
    }

    /// The zoom and scroll offsets of the active project's timeline.
    pub fn current_timeline_view(&self) -> Option<TimelineViewState> {
        self.current_project
            .and_then(|index| self.projects.get(index))
            .map(|project| project.timeline_view)
    }

    /// Keeps a timeline scroll or zoom with the project it belongs to.
    ///
    /// Each open tab has its own view, so panning a long project past its end
    /// cannot leave a shorter project looking empty when it is selected.
    pub fn remember_timeline_view(
        &mut self,
        pixels_per_frame: f32,
        viewport_x: f32,
        viewport_y: f32,
    ) {
        if !pixels_per_frame.is_finite()
            || pixels_per_frame <= 0.0
            || !viewport_x.is_finite()
            || !viewport_y.is_finite()
        {
            return;
        }
        if let Some(entry) = self
            .current_project
            .and_then(|index| self.projects.get_mut(index))
        {
            entry.timeline_view = TimelineViewState {
                pixels_per_frame,
                viewport_x,
                viewport_y,
            };
        }
    }

    /// Keeps every open project's remembered zoom inside the active limits.
    ///
    /// The zoom preferences can change while several projects are open. A
    /// project that is not active when the maximum is lowered still has to be
    /// reconciled, otherwise selecting its tab would restore a zoom the
    /// current limits no longer allow.
    pub fn clamp_timeline_zoom(&mut self, minimum_scale: f32, maximum_scale: f32) {
        if !minimum_scale.is_finite()
            || !maximum_scale.is_finite()
            || minimum_scale <= 0.0
            || maximum_scale < minimum_scale
        {
            return;
        }
        for project in &mut self.projects {
            let scale = &mut project.timeline_view.pixels_per_frame;
            if scale.is_finite() {
                *scale = scale.clamp(minimum_scale, maximum_scale);
            }
        }
    }

    pub fn request_save_current_project(&mut self) -> LifecycleStep {
        if self.pending_lifecycle.is_some() {
            return LifecycleStep::None;
        }
        let Some(index) = self.current_project else {
            return LifecycleStep::None;
        };
        if self.projects[index].workspace.project().path.is_none() {
            return self.begin_save_as(index, None);
        }
        self.save_project(index, None)
    }

    pub fn request_save_current_project_as(&mut self) -> LifecycleStep {
        if self.pending_lifecycle.is_some() {
            return LifecycleStep::None;
        }
        let Some(index) = self.current_project else {
            return LifecycleStep::None;
        };
        self.begin_save_as(index, None)
    }

    pub fn request_close_project(&mut self, index: usize) -> LifecycleStep {
        if self.pending_lifecycle.is_some() || index >= self.projects.len() {
            return LifecycleStep::None;
        }
        self.current_project = Some(index);
        if self.projects[index].workspace.project().dirty {
            self.begin_confirmation(index, LifecycleContinuation::CloseProject(index))
        } else {
            self.remove_project(index);
            LifecycleStep::ProjectClosed {
                project_index: index,
            }
        }
    }

    pub fn request_quit(&mut self, confirm_unsaved: bool) -> LifecycleStep {
        if self.pending_lifecycle.is_some() {
            return LifecycleStep::None;
        }
        if confirm_unsaved {
            self.continue_quit(0)
        } else {
            self.finish_quit()
        }
    }

    pub fn answer_save_confirmation(&mut self, decision: SaveDecision) -> LifecycleStep {
        let Some(PendingLifecycle::ConfirmSave {
            project_index,
            continuation,
        }) = self.pending_lifecycle.take()
        else {
            return LifecycleStep::None;
        };

        match decision {
            SaveDecision::Save => {
                if self.projects[project_index]
                    .workspace
                    .project()
                    .path
                    .is_none()
                {
                    self.begin_save_as(project_index, Some(continuation))
                } else {
                    self.save_project(project_index, Some(continuation))
                }
            }
            SaveDecision::Discard => self.complete_continuation(continuation),
            SaveDecision::Cancel => LifecycleStep::Cancelled,
        }
    }

    pub fn complete_save_path(&mut self, path: Option<&Path>) -> LifecycleStep {
        let Some(PendingLifecycle::ChooseSavePath {
            project_index,
            continuation,
        }) = self.pending_lifecycle.take()
        else {
            return LifecycleStep::None;
        };
        let Some(path) = path else {
            return LifecycleStep::Cancelled;
        };

        match self.projects[project_index]
            .workspace
            .project_mut()
            .save_as(path)
        {
            Ok(()) => {
                self.clear_project_recovery(project_index);
                self.record_backup(project_index);
                continuation.map_or(
                    LifecycleStep::ProjectSaved { project_index },
                    |continuation| self.complete_continuation(continuation),
                )
            }
            Err(message) => LifecycleStep::SaveFailed {
                project_index,
                message,
            },
        }
    }

    /// Every project with saved versions, for the all-projects browser.
    pub fn all_backup_projects(&self) -> Vec<BackupProject> {
        self.backup_store.projects()
    }

    /// The current project's backup directory, including the empty case so the
    /// single-project view can explain that nothing was saved yet.
    pub fn current_backup_project(&self) -> Option<BackupProject> {
        let path = self
            .projects
            .get(self.current_project_index()?)?
            .workspace
            .project()
            .path
            .clone()?;
        Some(BackupProject {
            key: self.backup_store.key_for(&path),
            label: path
                .file_stem()
                .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned()),
            path: Some(path.to_string_lossy().into_owned()),
            entries: self.backup_store.entries(&path),
        })
    }

    /// Opens one saved version addressed by its backup directory key.
    pub fn open_backup_entry(&mut self, key: &str, file_name: &str) -> Result<usize, String> {
        let backup_path = self.backup_store.path_for_key(key, file_name)?;
        // The manifest records the project the version came from; its directory
        // is what relative media in the restored session resolves against.
        let original = self
            .backup_store
            .project_manifest_path(key)
            .unwrap_or_default();
        let project = ProjectSession::load_recovery(&backup_path, &original)?;
        let name = self
            .backup_store
            .project_label(key)
            .filter(|name| !name.is_empty())
            .map_or_else(
                || "Restored backup".to_owned(),
                |name| format!("{name} (backup)"),
            );
        Ok(self.add_project_entry(project, name))
    }

    /// Removes every saved version of one project, addressed by its directory
    /// key, and returns how many versions that was.
    pub fn clear_backup_history(&mut self, key: &str) -> Result<usize, String> {
        self.backup_store.clear_key(key)
    }

    /// Removes one saved version addressed by its backup directory key.
    pub fn remove_backup_entry(&mut self, key: &str, file_name: &str) -> Result<(), String> {
        self.backup_store.remove_key(key, file_name)
    }

    /// Records the current state as a saved version on demand.
    pub fn record_backup_now(&mut self, project_index: usize) -> Result<(), String> {
        if !self.backup_enabled {
            return Err("backup history is disabled".to_owned());
        }
        let path = self
            .projects
            .get(project_index)
            .and_then(|project| project.workspace.project().path.clone())
            .ok_or_else(|| "save the project once before adding a version".to_owned())?;
        let bytes = self.projects[project_index]
            .workspace
            .project()
            .snapshot_bytes()?;
        match self.backup_store.record(&path, &bytes, self.backup_limit)? {
            Some(_) => {
                self.enforce_backup_budget();
                Ok(())
            }
            // Nothing was stored, so reporting success would refresh the list
            // and show the user a version that does not exist.
            None => Err(
                "no version was recorded: saved-version history is off for this project".to_owned(),
            ),
        }
    }

    pub fn backup_errors(&self) -> &[String] {
        &self.backup_errors
    }

    /// Turns saved-version history on or off, bounds how many copies are kept
    /// per project, and bounds the whole store.
    pub fn set_backup_history(&mut self, enabled: bool, limit: usize, total_limit_mb: u64) {
        self.backup_enabled = enabled;
        self.backup_limit = limit.clamp(1, 100);
        self.backup_total_limit_bytes = total_limit_mb.clamp(
            backup::MIN_BACKUP_TOTAL_LIMIT_MB,
            backup::MAX_BACKUP_TOTAL_LIMIT_MB,
        ) * 1024
            * 1024;
    }

    /// Points the backup store at another directory.
    ///
    /// Existing versions are not moved: the new location starts empty and the
    /// old one keeps whatever was written there, because a background copy
    /// could silently duplicate hundreds of megabytes.
    pub fn set_backup_directory(&mut self, root: Option<PathBuf>) {
        let custom = root.as_ref().filter(|path| path.is_absolute()).cloned();
        if let Some(root) = custom {
            self.backup_store.set_root(root);
        }
        #[cfg(not(test))]
        if root.is_none() {
            self.backup_store.set_root(backup::default_backup_root());
        }
    }

    /// The directory versions are currently written to.
    pub fn backup_directory(&self) -> std::path::PathBuf {
        self.backup_store.root().to_path_buf()
    }

    /// Prunes the oldest versions across projects until the store fits its
    /// budget. Manual and automatic saves both call this.
    fn enforce_backup_budget(&mut self) {
        if !self.backup_enabled {
            return;
        }
        match self
            .backup_store
            .enforce_total_budget(self.backup_total_limit_bytes)
        {
            Ok(_) => {}
            Err(error) => self.backup_errors.push(error),
        }
    }

    fn record_backup(&mut self, project_index: usize) {
        if !self.backup_enabled {
            return;
        }
        let Some(path) = self
            .projects
            .get(project_index)
            .and_then(|project| project.workspace.project().path.clone())
        else {
            return;
        };
        let bytes = match self.projects[project_index]
            .workspace
            .project()
            .snapshot_bytes()
        {
            Ok(bytes) => bytes,
            Err(error) => {
                self.backup_errors.push(error);
                return;
            }
        };
        if let Err(error) = self.backup_store.record(&path, &bytes, self.backup_limit) {
            self.backup_errors.push(error);
        }
        self.enforce_backup_budget();
    }

    pub fn tabs(&self) -> Vec<ProjectTab> {
        self.projects
            .iter()
            .map(|project| ProjectTab {
                name: project
                    .workspace
                    .project()
                    .path
                    .as_deref()
                    .and_then(Path::file_name)
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| project.untitled_name.clone()),
                dirty: project.workspace.project().dirty,
            })
            .collect()
    }

    pub fn workspace(&self, index: usize) -> Option<&WorkspaceModel> {
        self.projects.get(index).map(|project| &project.workspace)
    }

    pub fn workspace_mut(&mut self, index: usize) -> Option<&mut WorkspaceModel> {
        self.projects
            .get_mut(index)
            .map(|project| &mut project.workspace)
    }

    pub fn current_workspace(&self) -> Option<&WorkspaceModel> {
        self.current_project.and_then(|index| self.workspace(index))
    }

    pub fn current_workspace_mut(&mut self) -> Option<&mut WorkspaceModel> {
        let index = self.current_project?;
        self.workspace_mut(index)
    }

    pub fn hydrate_audio_plugins(
        &mut self,
        catalog: &audio_plugin::AudioPluginCatalog,
    ) -> audio_plugin::AudioPluginHydration {
        let mut combined = audio_plugin::AudioPluginHydration::default();
        for project in &mut self.projects {
            let result = project.workspace.hydrate_audio_plugins(catalog);
            combined.hydrated += result.hydrated;
            combined.deferred += result.deferred;
            for error in result.errors {
                if !combined.errors.contains(&error) {
                    combined.errors.push(error);
                }
            }
        }
        combined
    }

    /// Retries restoration that was deferred while a parameter edit was open.
    /// The UI shell calls this from its periodic UI pass, which covers every
    /// edit-ending path (commands, selection changes, project switches and
    /// window close) without hooking each callback separately.
    pub fn retry_deferred_audio_plugin_hydration(
        &mut self,
        catalog: &audio_plugin::AudioPluginCatalog,
    ) -> Option<audio_plugin::AudioPluginHydration> {
        if !self
            .projects
            .iter()
            .any(|project| project.workspace.audio_plugin_hydration_ready())
        {
            return None;
        }
        Some(self.hydrate_audio_plugins(catalog))
    }

    fn begin_confirmation(
        &mut self,
        project_index: usize,
        continuation: LifecycleContinuation,
    ) -> LifecycleStep {
        self.pending_lifecycle = Some(PendingLifecycle::ConfirmSave {
            project_index,
            continuation,
        });
        LifecycleStep::ConfirmSave {
            project_index,
            project_name: self.project_name(project_index),
        }
    }

    fn begin_save_as(
        &mut self,
        project_index: usize,
        continuation: Option<LifecycleContinuation>,
    ) -> LifecycleStep {
        self.pending_lifecycle = Some(PendingLifecycle::ChooseSavePath {
            project_index,
            continuation,
        });
        LifecycleStep::ChooseSavePath {
            project_index,
            suggested_path: self.suggested_save_path(project_index),
        }
    }

    fn save_project(
        &mut self,
        project_index: usize,
        continuation: Option<LifecycleContinuation>,
    ) -> LifecycleStep {
        match self.projects[project_index].workspace.project_mut().save() {
            Ok(()) => {
                self.clear_project_recovery(project_index);
                self.record_backup(project_index);
                continuation.map_or(
                    LifecycleStep::ProjectSaved { project_index },
                    |continuation| self.complete_continuation(continuation),
                )
            }
            Err(message) => LifecycleStep::SaveFailed {
                project_index,
                message,
            },
        }
    }

    fn complete_continuation(&mut self, continuation: LifecycleContinuation) -> LifecycleStep {
        match continuation {
            LifecycleContinuation::CloseProject(project_index) => {
                self.remove_project(project_index);
                LifecycleStep::ProjectClosed { project_index }
            }
            LifecycleContinuation::ContinueQuit(next_index) => self.continue_quit(next_index),
        }
    }

    fn continue_quit(&mut self, start_index: usize) -> LifecycleStep {
        let next_dirty = self
            .projects
            .iter()
            .enumerate()
            .skip(start_index)
            .find_map(|(index, project)| project.workspace.project().dirty.then_some(index));
        let Some(project_index) = next_dirty else {
            return self.finish_quit();
        };
        self.current_project = Some(project_index);
        self.begin_confirmation(
            project_index,
            LifecycleContinuation::ContinueQuit(project_index + 1),
        )
    }

    fn remove_project(&mut self, index: usize) {
        self.clear_project_recovery(index);
        self.projects.remove(index);
        self.current_project = if self.projects.is_empty() {
            None
        } else {
            Some(index.min(self.projects.len() - 1))
        };
    }

    fn allocate_project_instance_id(&mut self) -> u64 {
        let instance_id = self.next_project_instance_id;
        self.next_project_instance_id = self.next_project_instance_id.wrapping_add(1).max(1);
        instance_id
    }

    fn project_name(&self, index: usize) -> String {
        let project = &self.projects[index];
        project
            .workspace
            .project()
            .path
            .as_deref()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| project.untitled_name.clone())
    }

    fn suggested_save_path(&self, index: usize) -> PathBuf {
        let project = &self.projects[index];
        project.workspace.project().path.clone().unwrap_or_else(|| {
            PathBuf::from(format!("{}.{PROJECT_EXTENSION}", project.untitled_name))
        })
    }

    fn clear_project_recovery(&mut self, index: usize) {
        let Some(project) = self.projects.get_mut(index) else {
            return;
        };
        let previous = std::mem::replace(&mut project.recovery, ProjectRecoveryState::new());
        let mut ids = vec![previous.id];
        if let Some(claimed_id) = previous.claimed_id.filter(|id| id != &ids[0]) {
            ids.push(claimed_id);
        }
        for id in ids {
            self.suppressed_recovery_ids.insert(id.clone());
            if let Err(error) = self.recovery_store.request_remove(&id) {
                self.suppressed_recovery_ids.remove(&id);
                self.recovery_errors
                    .push(format!("Could not queue project recovery cleanup: {error}"));
            }
        }
    }

    fn clear_all_recoveries(&mut self) {
        for index in 0..self.projects.len() {
            self.clear_project_recovery(index);
        }
    }

    fn finish_quit(&mut self) -> LifecycleStep {
        self.clear_all_recoveries();
        LifecycleStep::QuitReady
    }

    #[cfg(test)]
    fn flush_recovery(&self) {
        self.recovery_store.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saved versions of the current project, addressed the way the backup window asks for them.
    fn stored_entries(app: &ApplicationModel) -> Vec<backup::BackupEntry> {
        app.current_backup_project()
            .map_or_else(Vec::new, |project| project.entries)
    }

    /// The directory key the backup window hands back when it opens or deletes a version.
    fn stored_key(app: &ApplicationModel) -> String {
        app.current_backup_project()
            .expect("the saved project has a backup directory")
            .key
    }

    #[test]
    fn launcher_is_visible_until_a_project_exists() {
        let mut app = ApplicationModel::default();
        assert!(app.launcher_visible());
        app.create_project(ProjectDefaults::default());
        assert!(!app.launcher_visible());
    }

    #[test]
    fn project_tabs_follow_qt_selection_and_close_order() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        let first_id = app.current_project_instance_id().expect("project exists");
        app.create_project(ProjectDefaults::default());
        let second_id = app.current_project_instance_id().expect("project exists");
        app.create_project(ProjectDefaults::default());
        let third_id = app.current_project_instance_id().expect("project exists");
        assert_ne!(first_id, second_id);
        assert_ne!(second_id, third_id);
        assert_eq!(app.current_project_index(), Some(2));
        assert!(app.select_project(1));
        assert_eq!(app.current_project_instance_id(), Some(second_id));
        assert!(matches!(
            app.request_close_project(1),
            LifecycleStep::ProjectClosed { project_index: 1 }
        ));
        assert_eq!(app.tabs().len(), 2);
        assert_eq!(app.current_project_index(), Some(1));
        assert_eq!(app.current_project_instance_id(), Some(third_id));
        assert_eq!(app.tabs()[1].name, "Untitled 3");
    }

    #[test]
    fn timeline_view_is_remembered_per_project() {
        let mut app = ApplicationModel::default();
        assert_eq!(app.current_timeline_view(), None);
        app.create_project(ProjectDefaults::default());
        assert_eq!(
            app.current_timeline_view(),
            Some(TimelineViewState::default())
        );
        // A long project panned well past the short project's end.
        app.remember_timeline_view(0.75, -934.0, -68.0);
        app.create_project(ProjectDefaults::default());
        // The new tab starts at its own origin instead of inheriting the pan.
        assert_eq!(
            app.current_timeline_view(),
            Some(TimelineViewState::default())
        );
        app.remember_timeline_view(2.0, -120.0, 0.0);
        assert!(app.select_project(0));
        assert_eq!(
            app.current_timeline_view(),
            Some(TimelineViewState {
                pixels_per_frame: 0.75,
                viewport_x: -934.0,
                viewport_y: -68.0,
            })
        );
        assert!(app.select_project(1));
        assert_eq!(
            app.current_timeline_view(),
            Some(TimelineViewState {
                pixels_per_frame: 2.0,
                viewport_x: -120.0,
                viewport_y: 0.0,
            })
        );
        // Invalid UI numbers never poison the saved view.
        app.remember_timeline_view(f32::NAN, -50.0, 0.0);
        app.remember_timeline_view(0.0, -50.0, 0.0);
        app.remember_timeline_view(1.0, f32::INFINITY, 0.0);
        assert_eq!(app.current_timeline_view().unwrap().pixels_per_frame, 2.0);
        assert_eq!(app.current_timeline_view().unwrap().viewport_x, -120.0);
    }

    #[test]
    fn clamping_timeline_zoom_covers_active_and_inactive_projects() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        app.remember_timeline_view(10.0, -500.0, -20.0);
        app.create_project(ProjectDefaults::default());
        app.remember_timeline_view(4.0, -30.0, 0.0);
        // The second project is active while the maximum zoom is lowered.
        app.clamp_timeline_zoom(0.5, 1.0);
        assert_eq!(
            app.current_timeline_view(),
            Some(TimelineViewState {
                pixels_per_frame: 1.0,
                viewport_x: -30.0,
                viewport_y: 0.0,
            })
        );
        // The inactive first project is reconciled too, so selecting it later
        // cannot bring the old 400% zoom back.
        assert!(app.select_project(0));
        assert_eq!(
            app.current_timeline_view(),
            Some(TimelineViewState {
                pixels_per_frame: 1.0,
                viewport_x: -500.0,
                viewport_y: -20.0,
            })
        );
        // Raising the limit later keeps the reconciled value.
        app.clamp_timeline_zoom(0.5, 10.0);
        assert_eq!(app.current_timeline_view().unwrap().pixels_per_frame, 1.0);
        // Invalid limits are ignored rather than corrupting every view.
        app.clamp_timeline_zoom(2.0, 1.0);
        app.clamp_timeline_zoom(f32::NAN, 1.0);
        assert_eq!(app.current_timeline_view().unwrap().pixels_per_frame, 1.0);
    }

    #[test]
    fn invalid_project_selection_preserves_current_tab() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        assert!(!app.select_project(10));
        assert_eq!(app.current_project_index(), Some(0));
    }

    #[test]
    fn project_selection_waits_for_a_pending_prompt() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        app.create_project(ProjectDefaults::default());
        let second_id = app.current_project_instance_id().expect("project exists");
        // An untitled project asks for a path when it is saved, and that prompt
        // belongs to the project it was raised for.
        assert!(matches!(
            app.request_save_current_project(),
            LifecycleStep::ChooseSavePath { .. }
        ));
        assert!(!app.select_project(0));
        assert_eq!(app.current_project_index(), Some(1));
        assert_eq!(app.current_project_instance_id(), Some(second_id));
        // Answering it releases the selection again.
        assert!(matches!(
            app.complete_save_path(None),
            LifecycleStep::Cancelled
        ));
        assert!(app.select_project(0));
        assert_eq!(app.current_project_index(), Some(0));
    }

    #[test]
    fn runtime_undo_limit_applies_to_existing_and_future_workspaces() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        {
            let workspace = app.current_workspace_mut().expect("project exists");
            let scene_id = workspace.selected_scene();
            let mut input = workspace.scene_settings(scene_id).expect("scene exists");
            input.width = 1_000;
            assert!(workspace.update_scene_settings(scene_id, input.clone()));
            input.width = 1_001;
            assert!(workspace.update_scene_settings(scene_id, input));
        }
        app.set_undo_limit(1);
        let workspace = app.current_workspace_mut().expect("project exists");
        assert!(workspace.undo());
        assert_eq!(workspace.selected_scene_settings().unwrap().width, 1_000);
        assert!(!workspace.undo());

        app.create_project(ProjectDefaults::default());
        let workspace = app.current_workspace_mut().expect("project exists");
        let scene_id = workspace.selected_scene();
        let mut input = workspace.scene_settings(scene_id).expect("scene exists");
        input.width = 1_100;
        assert!(workspace.update_scene_settings(scene_id, input.clone()));
        input.width = 1_101;
        assert!(workspace.update_scene_settings(scene_id, input));
        assert!(workspace.undo());
        assert_eq!(workspace.selected_scene_settings().unwrap().width, 1_100);
        assert!(!workspace.undo());
    }

    #[test]
    fn opening_replaces_only_the_clean_pathless_qt_placeholder() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        let placeholder_id = app.current_project_instance_id().expect("project exists");
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("replace-placeholder.aviqtl");
        ProjectSession::blank_with(ProjectDefaults::default())
            .save_as(&path)
            .expect("fixture project saves");

        assert_eq!(app.open_project(&path), Ok(0));
        assert_eq!(app.tabs().len(), 1);
        assert_ne!(app.current_project_instance_id(), Some(placeholder_id));
        assert_eq!(
            app.current_workspace()
                .and_then(|workspace| workspace.project().path.as_deref()),
            Some(path.as_path())
        );

        std::fs::remove_file(path).expect("fixture project removes");
    }

    #[test]
    fn opening_keeps_a_dirty_pathless_project_and_adds_a_tab() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        app.current_workspace_mut()
            .expect("project exists")
            .project_mut()
            .dirty = true;
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("keep-dirty-placeholder.aviqtl");
        ProjectSession::blank_with(ProjectDefaults::default())
            .save_as(&path)
            .expect("fixture project saves");

        assert_eq!(app.open_project(&path), Ok(1));
        assert_eq!(app.tabs().len(), 2);
        assert_eq!(app.current_project_index(), Some(1));

        std::fs::remove_file(path).expect("fixture project removes");
    }

    #[test]
    fn direct_save_falls_back_to_save_as_and_then_saves_in_place() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        app.current_workspace_mut()
            .expect("project exists")
            .project_mut()
            .dirty = true;
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("direct-save.aviqtl");

        assert_eq!(
            app.request_save_current_project(),
            LifecycleStep::ChooseSavePath {
                project_index: 0,
                suggested_path: PathBuf::from("Untitled 1.freya"),
            }
        );
        assert_eq!(
            app.complete_save_path(Some(&path)),
            LifecycleStep::ProjectSaved { project_index: 0 }
        );
        app.current_workspace_mut()
            .expect("project exists")
            .project_mut()
            .dirty = true;
        assert_eq!(
            app.request_save_current_project(),
            LifecycleStep::ProjectSaved { project_index: 0 }
        );
        assert!(
            !app.current_workspace()
                .expect("project exists")
                .project()
                .dirty
        );

        std::fs::remove_file(path).expect("saved project removes");
    }

    #[test]
    fn saving_keeps_version_history_and_restores_a_copy() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("backup-history.aviqtl");
        assert!(matches!(
            app.request_save_current_project(),
            LifecycleStep::ChooseSavePath { .. }
        ));
        assert_eq!(
            app.complete_save_path(Some(&path)),
            LifecycleStep::ProjectSaved { project_index: 0 }
        );
        assert_eq!(stored_entries(&app).len(), 1);

        // A second save records another version.
        app.current_workspace_mut()
            .expect("project exists")
            .project_mut()
            .dirty = true;
        assert_eq!(
            app.request_save_current_project(),
            LifecycleStep::ProjectSaved { project_index: 0 }
        );
        let entries = stored_entries(&app);
        assert_eq!(entries.len(), 2);
        assert!(entries[0].saved_at >= entries[1].saved_at);
        assert!(entries[0].size > 0);

        // Restoring opens an unsaved copy instead of overwriting the source.
        let key = stored_key(&app);
        let restored = app
            .open_backup_entry(&key, &entries[1].file_name)
            .expect("backup restores");
        assert_eq!(app.tabs().len(), 2);
        assert_eq!(app.current_project_index(), Some(restored));
        let project = app
            .current_workspace()
            .expect("restored project is current")
            .project();
        assert!(project.path.is_none());
        assert!(project.dirty);
        assert!(app.tabs().iter().any(|tab| tab.name.contains("(backup)")));

        // Removing one entry leaves the other. The restored copy is the current
        // project now, so the list is read back by key rather than by tab.
        app.remove_backup_entry(&key, &entries[0].file_name)
            .expect("backup removes");
        let remaining = app
            .all_backup_projects()
            .into_iter()
            .find(|project| project.key == key)
            .expect("the directory remains");
        assert_eq!(remaining.entries.len(), 1);
        assert!(app.backup_errors().is_empty());

        std::fs::remove_file(path).expect("saved project removes");
    }

    #[test]
    fn backup_history_browses_every_project_by_directory_key() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("backup-browse.aviqtl");
        assert!(matches!(
            app.request_save_current_project(),
            LifecycleStep::ChooseSavePath { .. }
        ));
        assert_eq!(
            app.complete_save_path(Some(&path)),
            LifecycleStep::ProjectSaved { project_index: 0 }
        );
        app.record_backup_now(0).expect("a version is recorded");

        let current = app
            .current_backup_project()
            .expect("the saved project has a backup directory");
        assert_eq!(
            current.label,
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default()
        );
        assert_eq!(current.entries.len(), 2);
        let projects = app.all_backup_projects();
        let browsed = projects
            .iter()
            .find(|project| project.path.as_deref() == Some(path.to_string_lossy().as_ref()))
            .expect("the project is listed across projects");
        assert_eq!(browsed.key, current.key);

        // Opening works by key alone, without the source project being open.
        let restored = app
            .open_backup_entry(&browsed.key, &browsed.entries[1].file_name)
            .expect("a listed version opens");
        assert_eq!(app.current_project_index(), Some(restored));
        assert!(app.tabs()[restored].name.contains("(backup)"));

        app.remove_backup_entry(&browsed.key, &browsed.entries[0].file_name)
            .expect("a listed version removes");
        let remaining = app
            .all_backup_projects()
            .into_iter()
            .find(|project| project.key == browsed.key)
            .expect("the directory remains");
        assert_eq!(remaining.entries.len(), 1);

        std::fs::remove_file(path).expect("saved project removes");
    }

    #[test]
    fn manual_versions_respect_the_limit_and_the_switch() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("manual-backup.aviqtl");
        assert!(matches!(
            app.request_save_current_project(),
            LifecycleStep::ChooseSavePath { .. }
        ));
        assert_eq!(
            app.complete_save_path(Some(&path)),
            LifecycleStep::ProjectSaved { project_index: 0 }
        );
        assert_eq!(stored_entries(&app).len(), 1);

        app.record_backup_now(0).expect("a version is recorded");
        assert_eq!(stored_entries(&app).len(), 2);

        // The configured limit prunes older copies immediately.
        app.set_backup_history(true, 1, 512);
        app.record_backup_now(0).expect("a version is recorded");
        assert_eq!(stored_entries(&app).len(), 1);

        // Turning history off refuses manual versions as well.
        app.set_backup_history(false, 20, 512);
        assert!(app.record_backup_now(0).is_err());

        std::fs::remove_file(path).expect("saved project removes");
    }

    #[test]
    fn dirty_project_close_supports_cancel_discard_and_pathless_save_as() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        app.current_workspace_mut()
            .expect("project exists")
            .project_mut()
            .dirty = true;

        assert!(matches!(
            app.request_close_project(0),
            LifecycleStep::ConfirmSave {
                project_index: 0,
                ..
            }
        ));
        assert_eq!(
            app.answer_save_confirmation(SaveDecision::Cancel),
            LifecycleStep::Cancelled
        );
        assert_eq!(app.tabs().len(), 1);

        assert!(matches!(
            app.request_close_project(0),
            LifecycleStep::ConfirmSave { .. }
        ));
        assert!(matches!(
            app.answer_save_confirmation(SaveDecision::Save),
            LifecycleStep::ChooseSavePath {
                project_index: 0,
                ..
            }
        ));
        assert_eq!(app.complete_save_path(None), LifecycleStep::Cancelled);
        assert_eq!(app.tabs().len(), 1);

        assert!(matches!(
            app.request_close_project(0),
            LifecycleStep::ConfirmSave { .. }
        ));
        assert_eq!(
            app.answer_save_confirmation(SaveDecision::Discard),
            LifecycleStep::ProjectClosed { project_index: 0 }
        );
        assert!(app.launcher_visible());
    }

    #[test]
    fn quit_visits_dirty_projects_in_tab_order() {
        let mut app = ApplicationModel::default();
        for dirty in [false, true, false, true] {
            let index = app.create_project(ProjectDefaults::default());
            app.workspace_mut(index)
                .expect("project exists")
                .project_mut()
                .dirty = dirty;
        }

        assert!(matches!(
            app.request_quit(true),
            LifecycleStep::ConfirmSave {
                project_index: 1,
                ..
            }
        ));
        assert!(matches!(
            app.answer_save_confirmation(SaveDecision::Discard),
            LifecycleStep::ConfirmSave {
                project_index: 3,
                ..
            }
        ));
        assert_eq!(
            app.answer_save_confirmation(SaveDecision::Discard),
            LifecycleStep::QuitReady
        );
        assert_eq!(app.tabs().len(), 4);
    }

    #[test]
    fn disabled_quit_confirmation_skips_dirty_projects() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        app.current_workspace_mut()
            .expect("project exists")
            .project_mut()
            .dirty = true;

        assert_eq!(app.request_quit(false), LifecycleStep::QuitReady);
        assert_eq!(app.tabs().len(), 1);
    }

    #[test]
    fn successful_save_as_resumes_a_deferred_close() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        app.current_workspace_mut()
            .expect("project exists")
            .project_mut()
            .dirty = true;
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("deferred-close.aviqtl");

        assert!(matches!(
            app.request_close_project(0),
            LifecycleStep::ConfirmSave { .. }
        ));
        assert!(matches!(
            app.answer_save_confirmation(SaveDecision::Save),
            LifecycleStep::ChooseSavePath { .. }
        ));
        assert_eq!(
            app.complete_save_path(Some(&path)),
            LifecycleStep::ProjectClosed { project_index: 0 }
        );
        assert!(path.exists());
        assert!(app.launcher_visible());

        std::fs::remove_file(path).expect("saved project removes");
    }

    #[test]
    fn failed_save_cancels_the_deferred_close() {
        let mut app = ApplicationModel::default();
        app.create_project(ProjectDefaults::default());
        app.current_workspace_mut()
            .expect("project exists")
            .project_mut()
            .dirty = true;
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("missing-parent").join("project.aviqtl");

        app.request_close_project(0);
        app.answer_save_confirmation(SaveDecision::Save);
        assert!(matches!(
            app.complete_save_path(Some(&path)),
            LifecycleStep::SaveFailed {
                project_index: 0,
                ..
            }
        ));
        assert_eq!(app.tabs().len(), 1);
        assert!(
            app.current_workspace()
                .expect("project remains")
                .project()
                .dirty
        );
        assert_eq!(
            app.current_workspace()
                .expect("project remains")
                .project()
                .path,
            None
        );
        assert_eq!(
            app.answer_save_confirmation(SaveDecision::Discard),
            LifecycleStep::None
        );
    }

    /// A snapshot that was half-written when the process died still has valid
    /// metadata and a file on disk, so the list shows it as recoverable. Opening
    /// it has to fail with a reason instead of panicking, and the failure must
    /// not consume the entry: the user can retry, copy the file out, or discard
    /// it deliberately.
    #[test]
    fn a_damaged_snapshot_fails_to_open_without_panicking_or_being_consumed() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("damaged-snapshot.recovery");
        std::fs::create_dir_all(&root).expect("recovery root creates");

        // A truncated document: real JSON, but not a project.
        let id = recovery::generate_recovery_id();
        let snapshot_name = format!("{id}-{}.aviqtl", recovery::generate_recovery_id());
        std::fs::write(
            root.join(&snapshot_name),
            br#"{"version":"0.7","scene":"unterminated"#,
        )
        .expect("damaged snapshot writes");
        let metadata = freya_nle_core::api::build_recovery_metadata(
            &id,
            "",
            "Damaged",
            "2026-11-06T00:00:00.000Z",
            &snapshot_name,
        )
        .expect("metadata is well formed");
        std::fs::write(
            root.join(format!("{id}.json")),
            serde_json::to_vec(&metadata).expect("metadata serializes"),
        )
        .expect("metadata writes");

        let mut app = ApplicationModel::with_recovery_root(root.clone());
        let entries = app.recovery_entries();
        assert_eq!(entries.len(), 1);
        let entry = entries.first().expect("the entry is listed");
        assert!(
            entry.is_valid(),
            "the metadata and file are both intact, so the list cannot tell"
        );

        let error = app
            .recover_project(&id)
            .expect_err("a truncated document cannot open");
        assert!(!error.is_empty(), "the refusal says why");
        assert!(
            app.recovery_entries().iter().any(|entry| entry.id == id),
            "a failed open keeps the snapshot: {error}"
        );
        assert!(app.tabs().is_empty(), "no project was added");

        // Discarding is the deliberate way out.
        assert_eq!(app.discard_recovery(&id), Ok(()));
        assert!(app.recovery_entries().is_empty());
        app.flush_recovery();
        drop(app);
        std::fs::remove_dir_all(root).expect("recovery root removes");
    }

    #[test]
    fn timed_backup_is_recovered_once_and_save_cleans_the_snapshot() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("recover-save.recovery");
        let mut interrupted = ApplicationModel::with_recovery_root(root.clone());
        let index = interrupted.create_project(ProjectDefaults::default());
        interrupted
            .workspace_mut(index)
            .expect("project exists")
            .project_mut()
            .dirty = true;
        interrupted.set_recovery_interval(Duration::from_secs(1));
        interrupted.projects[index].recovery.last_backup = Instant::now() - Duration::from_secs(2);
        assert!(interrupted.update_recovery().is_empty());
        interrupted.flush_recovery();
        assert_eq!(interrupted.recovery_store.entries().len(), 1);
        assert!(
            interrupted.recovery_entries().is_empty(),
            "a snapshot belonging to an open project is not an orphan to recover"
        );
        let live_id = interrupted.projects[index].recovery.id.clone();
        assert!(interrupted.recover_project(&live_id).is_err());
        drop(interrupted);

        let mut restarted = ApplicationModel::with_recovery_root(root.clone());
        let recovery = restarted
            .recovery_entries()
            .into_iter()
            .next()
            .expect("recovery is discovered");
        let recovery_id = recovery.id.clone();
        let recovered_index = restarted
            .recover_project(&recovery_id)
            .expect("recovery opens");
        assert!(restarted.recovery_entries().is_empty());
        assert!(
            restarted
                .workspace(recovered_index)
                .expect("recovered project exists")
                .project()
                .dirty
        );
        assert_eq!(
            restarted
                .workspace(recovered_index)
                .expect("recovered project exists")
                .project()
                .path,
            None
        );
        assert!(
            restarted.tabs()[recovered_index]
                .name
                .starts_with("Recovered - ")
        );
        assert_eq!(restarted.next_untitled_number, 2);
        assert!(restarted.recover_project(&recovery_id).is_err());
        assert_eq!(restarted.request_recovery_backup(recovered_index), Ok(true));
        restarted.flush_recovery();
        assert_eq!(restarted.recovery_store.entries().len(), 1);
        assert!(
            restarted.recovery_store.entries()[0]
                .display_name
                .starts_with("Recovered - ")
        );

        let temp = tempfile::tempdir().expect("temporary directory");
        let save_path = temp.path().join("recovered-save.aviqtl");
        assert!(matches!(
            restarted.request_save_current_project(),
            LifecycleStep::ChooseSavePath { .. }
        ));
        assert_eq!(
            restarted.complete_save_path(Some(&save_path)),
            LifecycleStep::ProjectSaved {
                project_index: recovered_index
            }
        );
        restarted.flush_recovery();
        drop(restarted);

        let clean_restart = ApplicationModel::with_recovery_root(root.clone());
        assert!(clean_restart.recovery_entries().is_empty());
        drop(clean_restart);
        std::fs::remove_file(save_path).expect("saved project removes");
        std::fs::remove_dir_all(root).expect("recovery root removes");
    }

    #[test]
    fn invalid_recovery_metadata_can_be_discarded_without_touching_other_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("recovery");
        std::fs::create_dir_all(&root).unwrap();
        let invalid = root.join("invalid.json");
        let outside = temp.path().join("outside.json");
        std::fs::write(&invalid, b"{}").unwrap();
        std::fs::write(&outside, b"keep").unwrap();
        let mut app = ApplicationModel::with_recovery_root(root.clone());
        let entry = app.recovery_entries().pop().unwrap();
        assert!(!entry.is_valid());
        assert!(
            app.discard_recovery("invalid-metadata:../outside.json")
                .is_err()
        );
        app.discard_recovery(&entry.id).unwrap();
        app.flush_recovery();
        assert!(app.recovery_entries().is_empty());
        drop(app);
        assert!(!invalid.exists());
        assert_eq!(std::fs::read(outside).unwrap(), b"keep");
        assert!(
            ApplicationModel::with_recovery_root(root)
                .recovery_entries()
                .is_empty()
        );
    }

    #[test]
    fn interrupted_generations_can_be_recovered_and_discarded_independently() {
        for recover_orphan in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("recovery");
            let mut app = ApplicationModel::with_recovery_root(root.clone());
            let index = app.create_project(ProjectDefaults::default());
            app.workspace_mut(index).unwrap().project_mut().dirty = true;
            assert_eq!(app.request_recovery_backup(index), Ok(true));
            app.flush_recovery();
            let normal = app.recovery_store.entries().pop().unwrap();
            let orphan_name = format!("{}-{}.aviqtl", normal.id, generate_recovery_id());
            let orphan_path = root.join(&orphan_name);
            let mut snapshot: serde_json::Value =
                serde_json::from_slice(&std::fs::read(normal.snapshot_path.unwrap()).unwrap())
                    .unwrap();
            snapshot["scenes"][0]["name"] = serde_json::json!("Interrupted version");
            std::fs::write(&orphan_path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
            drop(app);

            let mut app = ApplicationModel::with_recovery_root(root.clone());
            assert_eq!(app.recovery_entries().len(), 2);
            let (chosen, other) = if recover_orphan {
                (&orphan_name, &normal.id)
            } else {
                (&normal.id, &orphan_name)
            };
            let index = app.recover_project(chosen).unwrap();
            let scene_name = &app.workspace(index).unwrap().project().document.scenes[0].name;
            assert_eq!(scene_name == "Interrupted version", recover_orphan);
            assert!(app.recover_project(chosen).is_err());
            assert_eq!(app.recovery_entries().len(), 1);
            assert_eq!(app.request_recovery_backup(index), Ok(true));
            app.flush_recovery();
            if recover_orphan {
                let new_id = app.projects[index].recovery.id.clone();
                assert!(app.recover_project(&new_id).is_err());
            }
            assert!(
                app.recovery_entries()
                    .iter()
                    .any(|entry| &entry.id == other)
            );
            app.discard_recovery(other).unwrap();
            app.flush_recovery();
            drop(app);

            let app = ApplicationModel::with_recovery_root(root);
            assert!(app.recovery_entries().iter().any(|entry| entry.is_valid()));
            assert!(
                !app.recovery_entries()
                    .iter()
                    .any(|entry| &entry.id == other)
            );
        }
    }

    #[test]
    fn close_and_successful_quit_remove_their_recovery_snapshots() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("close-quit.recovery");
        let mut app = ApplicationModel::with_recovery_root(root.clone());
        for _ in 0..2 {
            let index = app.create_project(ProjectDefaults::default());
            app.workspace_mut(index)
                .expect("project exists")
                .project_mut()
                .dirty = true;
            assert_eq!(app.request_recovery_backup(index), Ok(true));
        }
        app.flush_recovery();
        assert_eq!(app.recovery_store.entries().len(), 2);
        assert!(app.recovery_entries().is_empty());

        assert!(matches!(
            app.request_close_project(0),
            LifecycleStep::ConfirmSave { .. }
        ));
        assert_eq!(
            app.answer_save_confirmation(SaveDecision::Discard),
            LifecycleStep::ProjectClosed { project_index: 0 }
        );
        app.flush_recovery();
        assert_eq!(app.recovery_store.entries().len(), 1);
        assert!(app.recovery_entries().is_empty());

        assert_eq!(app.request_quit(false), LifecycleStep::QuitReady);
        app.flush_recovery();
        drop(app);
        let restarted = ApplicationModel::with_recovery_root(root.clone());
        assert!(restarted.recovery_entries().is_empty());
        drop(restarted);
        std::fs::remove_dir_all(root).expect("recovery root removes");
    }
}
