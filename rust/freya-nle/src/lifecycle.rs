//! Project window ownership, save/close sequencing, and recovery presentation.

use crate::dialogs::{
    choose_aup_project_to_open, choose_aup2_project_to_open, choose_exo_object_to_import,
    choose_fragment_save_path, choose_fragment_to_import, choose_project_save_path,
    choose_project_to_open, insert_visible_window_geometry, install_opaque_window, json_i32,
    show_and_redraw, show_centered_and_redraw, show_error_dialog, show_info_dialog,
};
use crate::easing::refresh_easing_translations;
use crate::localization::{current_ui_language, localized, select_bundled_ui_translation};
use crate::object_settings::{
    initialize_timeline_object_catalog, sync_object_catalog, sync_object_settings,
};
use crate::packages::sync_plugin_permissions;
use crate::playback::PreviewRuntime;
use crate::projection::{sync_windows, update_vec_model};
use crate::settings::{
    project_defaults, sync_text_palette, sync_text_presets, sync_timeline_runtime_settings,
    system_theme_index,
};
use crate::shortcuts::reconcile_timeline_zoom;
use crate::{
    AboutWindow, AppTheme, BackupEntryData, BackupHistoryWindow, BackupProjectData,
    EasingConfigWindow, ExportWindow, LayerSettingsWindow, LogWindow, MainWindow, MarkNoteWindow,
    ObjectSettingsWindow, PackageManagerWindow, PluginPermissionWindow, ProjectLauncherWindow,
    ProjectRecoveryWindow, ProjectSettingsWindow, RecentProjectData, RecoveryEntryData,
    SaveConfirmationWindow, SceneSettingsWindow, SystemSettingsWindow, TimelineWindow,
};
use freya_nle_app::audio_plugin::AudioPluginCatalog;
use freya_nle_app::backup::BackupProject;
use freya_nle_app::effect_catalog::EffectCatalog;
use freya_nle_app::fragment::FRAGMENT_EXTENSION;
use freya_nle_app::mod_host::ModHost;
use freya_nle_app::settings::SettingsStore;
use freya_nle_app::{ApplicationModel, LifecycleStep, WorkspaceModel};
use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, LogicalSize, ModelRc, SharedString, VecModel};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct RecentProject {
    pub(super) name: String,
    pub(super) path: String,
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) fps: f64,
}

pub(super) struct LifecycleUi {
    pub(super) launcher: slint::Weak<ProjectLauncherWindow>,
    pub(super) recovery: slint::Weak<ProjectRecoveryWindow>,
    pub(super) main: slint::Weak<MainWindow>,
    pub(super) timeline: slint::Weak<TimelineWindow>,
    pub(super) save_confirmation: slint::Weak<SaveConfirmationWindow>,
    pub(super) mark_note: slint::Weak<MarkNoteWindow>,
    pub(super) backup_history: slint::Weak<BackupHistoryWindow>,
    pub(super) object_settings: slint::Weak<ObjectSettingsWindow>,
    pub(super) easing: slint::Weak<EasingConfigWindow>,
    pub(super) project_settings: slint::Weak<ProjectSettingsWindow>,
    pub(super) scene_settings: slint::Weak<SceneSettingsWindow>,
    pub(super) layer_settings: slint::Weak<LayerSettingsWindow>,
    pub(super) system_settings: slint::Weak<SystemSettingsWindow>,
    pub(super) export: slint::Weak<ExportWindow>,
    pub(super) package_manager: slint::Weak<PackageManagerWindow>,
    pub(super) plugin_permissions: slint::Weak<PluginPermissionWindow>,
    pub(super) about: slint::Weak<AboutWindow>,
    pub(super) log_window: slint::Weak<LogWindow>,
    pub(super) preview: Rc<RefCell<PreviewRuntime>>,
    pub(super) model: Rc<RefCell<ApplicationModel>>,
    pub(super) settings: Rc<RefCell<SettingsStore>>,
    pub(super) effect_catalog: Rc<RefCell<EffectCatalog>>,
    pub(super) audio_plugin_catalog: Rc<RefCell<AudioPluginCatalog>>,
    pub(super) mod_host: Rc<RefCell<ModHost>>,
    pub(super) quit_confirmed: Cell<bool>,
}

/// Shows the preview window unless the merged layout is active.
///
/// In the merged shape the preview lives inside the timeline, so the window
/// must stay hidden when a project opens instead of appearing next to it.
pub(super) fn show_preview_window(main: &MainWindow) {
    if main.get_merged_workspace() {
        let _ = main.hide();
    } else {
        let _ = show_and_redraw(main);
    }
}

/// Grows the timeline window when the merged layout needs more height than a
/// saved geometry provides, so the preview's transport bar is not clipped.
pub(super) fn ensure_timeline_height_for_preview(timeline: &TimelineWindow) {
    if !timeline.get_preview_visible() {
        return;
    }
    let window = timeline.window();
    let logical = window.size().to_logical(window.scale_factor());
    // Match the merged minimum in TimelineWindow so restoring a compact
    // layout only grows it as far as the editor needs.
    if logical.height < 500.0 {
        window.set_size(LogicalSize::new(logical.width, 500.0));
    }
}

/// Reconciles which window presents the workspace after the merged layout flips.
///
/// The merged shape keeps the preview window hidden, because the picture, the
/// transport and the project strip all live in the timeline; the separate shape
/// brings it back. Every path that flips `preview-visible` ends here, so the two
/// windows cannot disagree about the mode they are in.
pub(super) fn sync_workspace_presentation(main: &MainWindow, timeline: &TimelineWindow) {
    let merged = timeline.get_preview_visible();
    main.set_merged_workspace(merged);
    if merged {
        ensure_timeline_height_for_preview(timeline);
        let _ = main.hide();
    } else {
        let _ = show_and_redraw(main);
    }
}

/// Editor layouts place the preview in its own window.
///
/// Choosing one from the merged workspace must therefore leave that mode as
/// well as moving the windows: otherwise the preview window reappears while
/// the timeline keeps its inline copy and the menu still offers "separate".
/// Returns whether the merged mode was turned off, so the caller can persist it.
pub(super) fn leave_merged_workspace_for_editor_layout(
    main: &MainWindow,
    timeline: &TimelineWindow,
) -> bool {
    if !timeline.get_preview_visible() {
        return false;
    }
    timeline.set_preview_visible(false);
    sync_workspace_presentation(main, timeline);
    true
}

pub(super) struct WindowRefs<'a> {
    pub(super) launcher: &'a ProjectLauncherWindow,
    pub(super) recovery: &'a ProjectRecoveryWindow,
    pub(super) main: &'a MainWindow,
    pub(super) timeline: &'a TimelineWindow,
    pub(super) save_confirmation: &'a SaveConfirmationWindow,
    pub(super) mark_note: &'a MarkNoteWindow,
    pub(super) backup_history: &'a BackupHistoryWindow,
    pub(super) object_settings: &'a ObjectSettingsWindow,
    pub(super) easing: &'a EasingConfigWindow,
    pub(super) project_settings: &'a ProjectSettingsWindow,
    pub(super) scene_settings: &'a SceneSettingsWindow,
    pub(super) layer_settings: &'a LayerSettingsWindow,
    pub(super) system_settings: &'a SystemSettingsWindow,
    pub(super) package_manager: &'a PackageManagerWindow,
    pub(super) log_window: &'a LogWindow,
    pub(super) plugin_permissions: &'a PluginPermissionWindow,
    pub(super) about: &'a AboutWindow,
}

/// Shows what the last object-file import translated and what it had to preserve.
///
/// Only shown when something was preserved: a clean import should not interrupt the user with
/// a dialog, but an import that left placeholders explains why the picture differs.
///
/// Free-standing so the drop handler, which has the model but not this struct, can show the
/// same report; a dropped object file deserves the same explanation as an opened one.
pub(super) fn show_import_report(model: &mut ApplicationModel) {
    let report = model
        .current_workspace_mut()
        .and_then(|workspace| workspace.take_import_report());
    let Some(report) = report else {
        return;
    };
    if report.notes.is_empty() {
        return;
    }
    show_info_dialog(
        localized(
            "AviUtl object file imported",
            "已导入 AviUtl 物件文件",
            "AviUtl オブジェクトファイルを読み込みました",
        ),
        &report.details(12),
    );
}

/// Shows what a fragment import had to say.
///
/// A clean insert says nothing beyond the status line; a fragment made at another frame rate,
/// or one that had to move to clear existing objects, says so here.
pub(super) fn show_fragment_report(model: &mut ApplicationModel) {
    let report = model
        .current_workspace_mut()
        .and_then(|workspace| workspace.take_fragment_report());
    let Some(report) = report else {
        return;
    };
    if report.notes.is_empty() {
        return;
    }
    show_info_dialog(
        localized(
            "Fragment inserted",
            "已插入片段",
            "フラグメントを挿入しました",
        ),
        &report.details(12),
    );
}

/// Condenses a project import's per-object notes to one line per distinct note.
///
/// A single unsupported filter is repeated once for every object that carries
/// it, so the raw list for a large project is hundreds of identical lines.
fn import_notes_report(notes: &[String]) -> String {
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for note in notes {
        let note = crate::localization::localized_import_note(note);
        *counts.entry(note).or_insert(0) += 1;
    }
    let mut groups = counts.into_iter().collect::<Vec<_>>();
    groups.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    let header = localized(
        "{} import note(s); repeated notes are grouped:",
        "导入说明共 {} 条（重复的已合并）：",
        "インポートのメモ {} 件（重複はまとめました）:",
    )
    .replacen("{}", &notes.len().to_string(), 1);
    let mut lines = vec![header];
    lines.extend(
        groups
            .into_iter()
            .map(|(note, count)| format!("×{count}  {note}")),
    );
    lines.join("\n")
}

/// The window whose menu asked for a workspace layout change.
///
/// "Bring editor windows onto this screen" has to mean the screen the menu was
/// opened on: with the timeline on a second monitor, the preview's monitor is
/// the wrong answer. Only windows that carry a menu bar appear here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WorkspaceOrigin {
    Main,
    Timeline,
}

/// Trim the trailing `.0` from a layer field so the dialog starts with `10`
/// rather than `10.0`, while a fractional value keeps its decimals.
fn layer_number_text(value: f64) -> String {
    if !value.is_finite() || value == 0.0 {
        return "0".to_owned();
    }
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        value.to_string()
    }
}

/// `2026-11-06T02:30:00.000Z` shown as `2026-11-06 02:30:00`.
fn backup_time_text(saved_at: &str) -> String {
    let date = saved_at.get(0..10).unwrap_or_default();
    let time = saved_at.get(11..19).unwrap_or_default();
    if date.is_empty() || time.is_empty() {
        saved_at.to_owned()
    } else {
        format!("{date} {time}")
    }
}

fn backup_project_data(project: BackupProject) -> BackupProjectData {
    BackupProjectData {
        key: SharedString::from(project.key),
        label: SharedString::from(project.label),
        detail: SharedString::from(project.path.unwrap_or_default()),
        entries: ModelRc::new(VecModel::from(
            project
                .entries
                .into_iter()
                .map(|entry| BackupEntryData {
                    file_name: SharedString::from(entry.file_name),
                    saved_at: SharedString::from(backup_time_text(&entry.saved_at)),
                    size_text: SharedString::from(backup_size_text(entry.size)),
                })
                .collect::<Vec<_>>(),
        )),
    }
}

fn backup_size_text(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Hides a window if it still exists.
///
/// Every window handle here is weak, because the user can close any of them and
/// the application has to keep running.
fn hide_window<W: slint::ComponentHandle>(window: &slint::Weak<W>) {
    if let Some(window) = window.upgrade() {
        let _ = window.hide();
    }
}

/// Applies the theme choice to one window and to its native chrome, so a light
/// OS appearance cannot leave a light titlebar above dark content.
///
/// A macro rather than a function because `ComponentHandle::global` is bound to
/// the component type, and these are eighteen different generated types.
macro_rules! apply_theme {
    ($windows:expr, $window:ident, $theme_index:expr, $dark:expr) => {
        if let Some(window) = $windows.$window.upgrade() {
            window
                .global::<AppTheme>()
                .set_preference_index($theme_index);
            crate::dialogs::apply_native_window_appearance(window.window(), $dark);
        }
    };
}

impl LifecycleUi {
    /// Shows the note editor for the mark under the playhead.
    ///
    /// The frame travels in the window, so the save path always edits the mark
    /// the dialog displays rather than whatever is under the playhead later.
    pub(super) fn edit_mark_note(&self) {
        let Some(dialog) = self.mark_note.upgrade() else {
            return;
        };
        let target = {
            let model = self.model.borrow();
            model.current_workspace().and_then(|workspace| {
                workspace.mark_at_playhead().map(|mark| {
                    let rate = workspace
                        .scene_settings(workspace.selected_scene())
                        .map_or(60, |scene| crate::projection::scene_frame_rate(scene.fps));
                    (mark.frame, mark.note, rate)
                })
            })
        };
        let Some((frame, note, rate)) = target else {
            return;
        };
        dialog.set_frame(frame);
        let timecode = crate::projection::mark_timecode(frame, rate);
        dialog.set_frame_text(SharedString::from(match current_ui_language() {
            crate::localization::UiLanguage::English => format!("Frame {frame}  ·  {timecode}"),
            crate::localization::UiLanguage::SimplifiedChinese => {
                format!("帧 {frame}  ·  {timecode}")
            }
            crate::localization::UiLanguage::Japanese => {
                format!("フレーム {frame}  ·  {timecode}")
            }
        }));
        dialog.set_note(SharedString::from(note));
        // The dialog belongs over whichever editor window is in front: the
        // merged layout hides the preview window, so the timeline is the parent.
        if let Some(timeline) = self.timeline.upgrade()
            && timeline.window().is_visible()
        {
            let _ = show_centered_and_redraw(&dialog, &timeline);
        } else if let Some(main) = self.main.upgrade() {
            let _ = show_centered_and_redraw(&dialog, &main);
        } else {
            let _ = show_and_redraw(&dialog);
        }
    }

    /// Opens the layer settings dialog for one layer, filled from the scene.
    ///
    /// The dialog edits one layer at a time; its fields are strings because the
    /// host parses them and reports a bad number or colour without closing.
    pub(super) fn open_layer_settings(&self, layer: i32) {
        let Some(dialog) = self.layer_settings.upgrade() else {
            return;
        };
        let Some(input) = ({
            let model = self.model.borrow();
            model
                .current_workspace()
                .map(|workspace| workspace.layer_settings_for(layer))
        }) else {
            return;
        };
        dialog.set_validation_message(SharedString::new());
        dialog.set_target_layer(layer);
        dialog.set_layer_name(SharedString::from(input.name));
        dialog.set_layer_background(SharedString::from(input.background));
        dialog.set_offset_x(SharedString::from(layer_number_text(input.x)));
        dialog.set_offset_y(SharedString::from(layer_number_text(input.y)));
        dialog.set_offset_z(SharedString::from(layer_number_text(input.z)));
        dialog.set_volume_percent(SharedString::from(layer_number_text(input.volume_percent)));
        if let Some(timeline) = self.timeline.upgrade()
            && timeline.window().is_visible()
        {
            let _ = show_centered_and_redraw(&dialog, &timeline);
        } else if let Some(main) = self.main.upgrade() {
            let _ = show_centered_and_redraw(&dialog, &main);
        } else {
            let _ = show_and_redraw(&dialog);
        }
    }

    /// Shows the saved-version history of the current project.
    pub(super) fn open_backup_history(&self) {
        self.sync_backup_history();
        let Some(window) = self.backup_history.upgrade() else {
            return;
        };
        if let Some(timeline) = self.timeline.upgrade()
            && timeline.window().is_visible()
        {
            let _ = show_centered_and_redraw(&window, &timeline);
        } else if let Some(main) = self.main.upgrade() {
            let _ = show_centered_and_redraw(&window, &main);
        } else {
            let _ = show_and_redraw(&window);
        }
    }

    /// Re-reads the backup list into the open window.
    ///
    /// The single-project view and the widened all-projects view share one
    /// model: every row knows which backup directory it belongs to, so opening
    /// and deleting work the same way in both modes.
    /// Reports how many versions a clear removed.
    pub(super) fn report_backup_cleared(&self, count: usize) {
        let message = freya_nle_app::status_message!(
            "Removed {count} saved version(s)",
            "已删除 {count} 个已保存版本",
            "保存済みバージョンを {count} 件削除しました"
        );
        if let Some(workspace) = self.model.borrow_mut().current_workspace_mut() {
            workspace.report_status(message);
        }
    }

    pub(super) fn sync_backup_history(&self) {
        let Some(window) = self.backup_history.upgrade() else {
            return;
        };
        let model = self.model.borrow();
        let project_name = model
            .current_project_index()
            .and_then(|index| model.tabs().get(index).map(|tab| tab.name.clone()))
            .unwrap_or_default();
        let projects = if window.get_all_projects() {
            model
                .all_backup_projects()
                .into_iter()
                .map(backup_project_data)
                .collect::<Vec<_>>()
        } else {
            model
                .current_backup_project()
                .map(backup_project_data)
                .into_iter()
                .collect::<Vec<_>>()
        };
        window.set_project_name(SharedString::from(project_name));
        window.set_projects(ModelRc::new(VecModel::from(projects)));
    }

    pub(super) fn workspace_action(&self, action: &str, origin: WorkspaceOrigin) {
        let (Some(main), Some(timeline), Some(objects)) = (
            self.main.upgrade(),
            self.timeline.upgrade(),
            self.object_settings.upgrade(),
        ) else {
            return;
        };
        let windows = [
            ("main", main.window()),
            ("timeline", timeline.window()),
            ("objectSettings", objects.window()),
        ];
        let origin_window = match origin {
            WorkspaceOrigin::Main => main.window(),
            WorkspaceOrigin::Timeline => timeline.window(),
        };
        // The menu that was used decides the screen; the preview window is only
        // the fallback for a window that has no monitor yet. The monitor's own
        // scale factor is what the whole layout is expressed in, saving it as
        // well as applying it, so a layout saved on one display and restored on
        // another keeps its proportions.
        let (screen, reference_scale) = monitor_screen(origin_window)
            .or_else(|| monitor_screen(main.window()))
            .unwrap_or((crate::dialogs::WindowGeometry::new(32, 48, 1280, 800), 1.0));
        if action == "save" {
            let mut layout = serde_json::Map::new();
            for (id, window) in windows {
                layout.insert(
                    id.into(),
                    serde_json::json!({
                        "geometry": crate::dialogs::WindowGeometry::capture_at(
                            window,
                            reference_scale,
                        )
                        .json(),
                        "visible": window.is_visible(),
                    }),
                );
            }
            let mut settings = self.settings.borrow().snapshot();
            settings.insert(
                "editorWorkspaceLayout".into(),
                serde_json::Value::Object(layout),
            );
            if let Err(message) = self.settings.borrow_mut().apply(settings) {
                crate::dialogs::show_error_dialog(&message);
            }
            return;
        }
        // AviUtl2's layout is one window with the preview above the layer area.
        // These two actions switch between that shape and separate windows
        // without changing the saved geometry of either form.
        if action == "merged" || action == "separate" {
            let merged = action == "merged";
            timeline.set_preview_visible(merged);
            sync_workspace_presentation(&main, &timeline);
            let mut settings = self.settings.borrow().snapshot();
            settings.insert("timelinePreviewVisible".into(), serde_json::json!(merged));
            if let Err(message) = self.settings.borrow_mut().apply(settings) {
                crate::dialogs::show_error_dialog(&message);
            }
            return;
        }
        let defaults = editor_layout(screen, "editing");
        if action == "recover-screen" {
            for ((_, window), fallback) in windows.iter().zip(defaults) {
                let current = crate::dialogs::WindowGeometry::capture_at(window, reference_scale);
                let Some(geometry) = recover_window_geometry(current, screen, fallback) else {
                    continue;
                };
                apply_window_geometry(window, geometry, reference_scale);
            }
            return;
        }
        if matches!(action, "editing" | "animation" | "audio")
            && leave_merged_workspace_for_editor_layout(&main, &timeline)
        {
            let mut settings = self.settings.borrow().snapshot();
            settings.insert("timelinePreviewVisible".into(), serde_json::json!(false));
            if let Err(message) = self.settings.borrow_mut().apply(settings) {
                crate::dialogs::show_error_dialog(&message);
            }
        }
        let defaults = editor_layout(screen, action);
        let saved = self
            .settings
            .borrow()
            .value("editorWorkspaceLayout")
            .cloned();
        for ((id, window), fallback) in windows.into_iter().zip(defaults) {
            let saved_window = if action == "restore" {
                saved.as_ref().and_then(|layout| layout.get(id))
            } else {
                None
            };
            let mut geometry = crate::dialogs::WindowGeometry::from_value(
                saved_window.and_then(|entry| entry.get("geometry")),
                fallback,
            );
            geometry.width = geometry.width.min(screen.width).max(1);
            geometry.height = geometry.height.min(screen.height).max(1);
            geometry.x = geometry
                .x
                .clamp(screen.x, screen.x + screen.width - geometry.width);
            geometry.y = geometry
                .y
                .clamp(screen.y, screen.y + screen.height - geometry.height);
            apply_window_geometry(window, geometry, reference_scale);
            if saved_window
                .and_then(|entry| entry.get("visible"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true)
            {
                let _ = window.show();
                // Restore shows the windows directly instead of going through
                // `show_and_redraw`, so the native frame never got the
                // appearance `sync_live_settings` could not apply while the
                // window did not exist yet.
                match id {
                    "main" => install_opaque_window(&main),
                    "timeline" => install_opaque_window(&timeline),
                    _ => install_opaque_window(&objects),
                }
            } else {
                let _ = window.hide();
            }
            window.set_maximized(geometry.maximized);
        }
    }

    pub(super) fn handle(&self, mut step: LifecycleStep) {
        loop {
            if !matches!(step, LifecycleStep::ConfirmSave { .. }) {
                if let Some(main) = self.main.upgrade() {
                    main.set_save_confirmation_visible(false);
                    // A confirmation raised before switching to the merged
                    // layout must not leave the preview window behind.
                    if main.get_merged_workspace() {
                        let _ = main.hide();
                    }
                }
                // The timeline window carries its own menu bar; the items that act
                // on the project have to grey out with the preview window's.
                if let Some(timeline) = self.timeline.upgrade() {
                    timeline.set_save_confirmation_visible(false);
                }
                if let Some(dialog) = self.save_confirmation.upgrade() {
                    let _ = dialog.hide();
                }
                // A mark note belongs to the project it was opened for, so a save
                // question or a project switch must not leave it on screen.
                if let Some(dialog) = self.mark_note.upgrade() {
                    let _ = dialog.hide();
                }
            }

            match step {
                LifecycleStep::None | LifecycleStep::Cancelled => return,
                LifecycleStep::ConfirmSave { project_name, .. } => {
                    self.sync();
                    let mut merged = false;
                    if let Some(main) = self.main.upgrade() {
                        merged = main.get_merged_workspace();
                        main.set_save_confirmation_visible(true);
                        show_preview_window(&main);
                    }
                    if let Some(dialog) = self.save_confirmation.upgrade() {
                        dialog.set_project_name(project_name.into());
                        // The merged layout hides the preview window, so the
                        // timeline is the window the dialog belongs over there;
                        // everywhere else it stays over the preview window.
                        let _ = match (merged, self.timeline.upgrade()) {
                            (true, Some(timeline)) if timeline.window().is_visible() => {
                                show_centered_and_redraw(&dialog, &timeline)
                            }
                            _ => match self.main.upgrade() {
                                Some(main) => show_centered_and_redraw(&dialog, &main),
                                None => show_and_redraw(&dialog),
                            },
                        };
                    }
                    if let Some(timeline) = self.timeline.upgrade() {
                        timeline.set_save_confirmation_visible(true);
                    }
                    return;
                }
                LifecycleStep::ChooseSavePath { suggested_path, .. } => {
                    let path = choose_project_save_path(&suggested_path);
                    step = self.model.borrow_mut().complete_save_path(path.as_deref());
                }
                LifecycleStep::ProjectSaved { project_index } => {
                    self.record_recent_project(project_index);
                    self.sync();
                    return;
                }
                LifecycleStep::ProjectClosed { .. } => {
                    self.sync();
                    if self.model.borrow().launcher_visible() {
                        if let Some(main) = self.main.upgrade() {
                            let _ = main.hide();
                        }
                        if let Some(launcher) = self.launcher.upgrade() {
                            sync_launcher(&launcher, &self.settings.borrow());
                            let _ = show_and_redraw(&launcher);
                        }
                        self.show_recoveries_if_available();
                    }
                    return;
                }
                LifecycleStep::QuitReady => {
                    self.quit_confirmed.set(true);
                    self.hide_all_windows();
                    return;
                }
                LifecycleStep::SaveFailed { message, .. } => {
                    self.sync();
                    show_error_dialog(&message);
                    return;
                }
            }
        }
    }

    pub(super) fn open_project_dialog(&self, from_launcher: bool) {
        if self.model.borrow().lifecycle_pending() {
            return;
        }
        let Some(path) = choose_project_to_open() else {
            return;
        };
        self.open_project_path(&path, from_launcher);
    }

    /// Creates a project from an AviUtl object file.
    ///
    /// This is AviUtl's "new project from object file": the file's header decides the
    /// resolution, frame rate, and audio rate, and its objects become the first scene, so a
    /// downloaded `.exo` turns into a project in one step instead of importing into a blank
    /// project that has the wrong settings.
    pub(super) fn new_project_from_exo_file(&self) {
        if self.model.borrow().lifecycle_pending() {
            return;
        }
        let Some(path) = choose_exo_object_to_import() else {
            return;
        };
        let file = match freya_nle_app::exo_import::load_object_file(&path) {
            Ok(file) => file,
            Err(message) => {
                show_error_dialog(&message);
                return;
            }
        };
        let mut defaults = crate::settings::project_defaults(&self.settings.borrow());
        defaults.width = file.header.width;
        defaults.height = file.header.height;
        defaults.fps = file.header.fps();
        defaults.sample_rate = file.header.audio_rate;
        defaults.duration = defaults.duration.max(file.header.length).max(1);
        let index = self.model.borrow_mut().create_project(defaults);
        let imported = {
            let catalog = self.effect_catalog.borrow();
            let scripts =
                freya_nle_app::script_catalog::catalog_from_settings(&self.settings.borrow());
            let mut model = self.model.borrow_mut();
            let Some(workspace) = model.workspace_mut(index) else {
                return;
            };
            // The project exists now, so a failure here leaves an empty one behind rather than
            // nothing; say so instead of showing an empty timeline without a word.
            if workspace
                .append_exo_object_file_with_scripts(
                    &file,
                    &catalog,
                    freya_nle_app::MAX_TIMELINE_LAYERS,
                    scripts.as_ref(),
                )
                .is_some()
            {
                Ok(())
            } else {
                Err(workspace.status().to_owned())
            }
        };
        self.sync();
        match imported {
            Ok(()) => self.report_import(),
            Err(status) => show_error_dialog(&status),
        }
        if let Some(main) = self.main.upgrade() {
            show_preview_window(&main);
        }
        if let Some(timeline) = self.timeline.upgrade() {
            let _ = show_and_redraw(&timeline);
        }
        if let Some(launcher) = self.launcher.upgrade() {
            let _ = launcher.hide();
        }
    }

    /// Shows what the last import translated and what it had to preserve.
    fn report_import(&self) {
        show_import_report(&mut self.model.borrow_mut());
    }

    /// Opens an AviUtl project file (`.aup`) as a new project.
    ///
    /// A project carries several scenes plus the objects of each, so this replaces the
    /// "one object file, one scene" import with a whole document. Every scene keeps its own
    /// frame size and length; the clips are placed by the same importer an object file uses.
    pub(super) fn new_project_from_aup_file(&self) {
        if self.model.borrow().lifecycle_pending() {
            return;
        }
        let Some(path) = choose_aup_project_to_open() else {
            return;
        };
        self.open_aup_project_path(&path, false);
    }

    /// Opens one AviUtl project file as a new project.
    pub(super) fn open_aup_project_path(&self, path: &Path, from_launcher: bool) {
        if self.model.borrow().lifecycle_pending() {
            return;
        }
        let file = match freya_nle_app::aup_import::load_project(path) {
            Ok(file) => file,
            Err(message) => {
                show_error_dialog(&message);
                return;
            }
        };
        let defaults = project_defaults(&self.settings.borrow());
        let planned = {
            let catalog = self.effect_catalog.borrow();
            let scripts =
                freya_nle_app::script_catalog::catalog_from_settings(&self.settings.borrow());
            freya_nle_app::aup_import::plan_project(&file, &catalog, scripts.as_ref(), defaults)
        };
        let planned = match planned {
            Ok(planned) => planned,
            Err(message) => {
                show_error_dialog(&message);
                return;
            }
        };
        let freya_nle_app::aup_import::PlannedProject {
            document,
            selected_scene,
            notes,
        } = planned;
        self.install_imported_project(
            path,
            document,
            notes,
            selected_scene,
            from_launcher,
            localized(
                "AviUtl project imported",
                "已导入 AviUtl 工程",
                "AviUtl プロジェクトを読み込みました",
            ),
        );
    }

    /// Opens an AviUtl2 project file (`.aup2`) as a new project.
    pub(super) fn new_project_from_aup2_file(&self) {
        if self.model.borrow().lifecycle_pending() {
            return;
        }
        let Some(path) = choose_aup2_project_to_open() else {
            return;
        };
        self.open_aup2_project_path(&path, false);
    }

    /// Opens one AviUtl2 project file as a new project.
    pub(super) fn open_aup2_project_path(&self, path: &Path, from_launcher: bool) {
        if self.model.borrow().lifecycle_pending() {
            return;
        }
        let file = match freya_nle_app::aup2_import::load_project(path) {
            Ok(file) => file,
            Err(message) => {
                show_error_dialog(&message);
                return;
            }
        };
        let defaults = project_defaults(&self.settings.borrow());
        let planned = {
            let catalog = self.effect_catalog.borrow();
            let scripts =
                freya_nle_app::script_catalog::catalog_from_settings(&self.settings.borrow());
            freya_nle_app::aup2_import::plan_project(&file, &catalog, scripts.as_ref(), defaults)
        };
        let planned = match planned {
            Ok(planned) => planned,
            Err(message) => {
                show_error_dialog(&message);
                return;
            }
        };
        let freya_nle_app::aup2_import::PlannedProject {
            document,
            selected_scene,
            notes,
        } = planned;
        self.install_imported_project(
            path,
            document,
            notes,
            selected_scene,
            from_launcher,
            localized(
                "AviUtl2 project imported",
                "已导入 AviUtl2 工程",
                "AviUtl2 プロジェクトを読み込みました",
            ),
        );
    }

    /// Installs a document an importer built as a new, unsaved project.
    fn install_imported_project(
        &self,
        path: &Path,
        document: freya_nle_core::api::ProjectDocument,
        notes: Vec<String>,
        selected_scene: i32,
        from_launcher: bool,
        title: &str,
    ) {
        let bytes = match serde_json::to_vec(&document) {
            Ok(bytes) => bytes,
            Err(error) => {
                show_error_dialog(&format!("{path:?}: {error}"));
                return;
            }
        };
        let mut session = match freya_nle_app::project_io::ProjectSession::from_json(&bytes) {
            Ok(session) => session,
            Err(error) => {
                show_error_dialog(&error);
                return;
            }
        };
        // The project has no file of its own yet, but its media paths were authored beside
        // the file it came from, so that directory is what relative media resolves against.
        session.media_directory = path.parent().map(Path::to_path_buf);
        session.dirty = true;
        let index = self.model.borrow_mut().add_project_session(session);
        // AviUtl opens the scene it was editing; landing on the first one would hide the
        // work the author was looking at.
        if let Some(workspace) = self.model.borrow_mut().workspace_mut(index) {
            workspace.switch_scene(selected_scene);
        }
        self.sync();
        if let Some(main) = self.main.upgrade() {
            show_preview_window(&main);
        }
        if let Some(timeline) = self.timeline.upgrade() {
            let _ = show_and_redraw(&timeline);
        }
        if from_launcher && let Some(launcher) = self.launcher.upgrade() {
            let _ = launcher.hide();
        }
        if from_launcher && let Some(recovery) = self.recovery.upgrade() {
            let _ = recovery.hide();
        }
        // Show the report after the editor windows so its window is the one
        // focused at the end of this event-loop turn (the old native message
        // box was modal and could be shown first).
        if !notes.is_empty() {
            show_info_dialog(title, &import_notes_report(&notes));
        }
    }

    /// Imports an AviUtl ExEdit object file into the current scene.
    ///
    /// AviUtl's own "import object file" appends the file's objects after the existing data.
    /// Frames keep their relative positions, and the layer offset lets a file authored on a
    /// different layer count land beside the current work instead of on top of it.
    pub(super) fn import_exo_object_file(&self) {
        if self.model.borrow().lifecycle_pending() {
            return;
        }
        let Some(path) = choose_exo_object_to_import() else {
            return;
        };
        let file = match freya_nle_app::exo_import::load_object_file(&path) {
            Ok(file) => file,
            Err(message) => {
                show_error_dialog(&message);
                return;
            }
        };
        let catalog = self.effect_catalog.borrow();
        let imported = {
            let scripts =
                freya_nle_app::script_catalog::catalog_from_settings(&self.settings.borrow());
            let mut model = self.model.borrow_mut();
            let Some(workspace) = model.current_workspace_mut() else {
                show_error_dialog(localized(
                    "Open a project before importing an object file.",
                    "请先打开一个项目，再导入物件文件。",
                    "オブジェクトファイルを読み込む前にプロジェクトを開いてください。",
                ));
                return;
            };
            workspace.append_exo_object_file_with_scripts(
                &file,
                &catalog,
                freya_nle_app::MAX_TIMELINE_LAYERS,
                scripts.as_ref(),
            )
        };
        drop(catalog);
        if imported.is_some() {
            self.report_import();
            self.sync();
            if let Some(timeline) = self.timeline.upgrade() {
                let _ = show_and_redraw(&timeline);
            }
        } else {
            let message = self
                .model
                .borrow()
                .current_workspace()
                .map(|workspace| workspace.status().to_owned())
                .unwrap_or_default();
            show_error_dialog(&message);
        }
    }

    /// Inserts a fragment into the current scene.
    ///
    /// A fragment holds this build's own clips, so nothing is translated and nothing is
    /// skipped: what arrives is exactly what was saved.
    pub(super) fn import_fragment(&self) {
        if self.model.borrow().lifecycle_pending() {
            return;
        }
        let Some(path) = choose_fragment_to_import() else {
            return;
        };
        let fragment = match freya_nle_app::fragment::load_fragment(&path) {
            Ok(fragment) => fragment,
            Err(message) => {
                show_error_dialog(&message);
                return;
            }
        };
        let imported = {
            let mut model = self.model.borrow_mut();
            let Some(workspace) = model.current_workspace_mut() else {
                show_error_dialog(localized(
                    "Open a project before inserting a fragment.",
                    "请先打开一个项目，再插入片段。",
                    "フラグメントを挿入する前にプロジェクトを開いてください。",
                ));
                return;
            };
            workspace.append_fragment(&fragment, freya_nle_app::MAX_TIMELINE_LAYERS)
        };
        if imported.is_some() {
            self.hydrate_audio_plugins();
            self.report_fragment();
            self.sync();
            if let Some(timeline) = self.timeline.upgrade() {
                let _ = show_and_redraw(&timeline);
            }
        } else {
            let message = self
                .model
                .borrow()
                .current_workspace()
                .map(|workspace| workspace.status().to_owned())
                .unwrap_or_default();
            show_error_dialog(&message);
        }
    }

    /// Shows what a fragment import had to say.
    fn report_fragment(&self) {
        show_fragment_report(&mut self.model.borrow_mut());
    }

    /// Writes the selection, or the whole scene, as a fragment.
    pub(super) fn export_fragment(&self) {
        let exported = self
            .model
            .borrow()
            .current_workspace()
            .and_then(|workspace| workspace.export_fragment());
        let Some((fragment, report)) = exported else {
            show_error_dialog(localized(
                "This scene has no clips to export.",
                "当前场景没有可导出的片段。",
                "このシーンには書き出せるクリップがありません。",
            ));
            return;
        };
        let suggested = self
            .model
            .borrow()
            .current_workspace()
            .and_then(|workspace| workspace.project().path.clone())
            .and_then(|path| {
                path.file_stem()
                    .map(|stem| PathBuf::from(stem).with_extension(FRAGMENT_EXTENSION))
            })
            .unwrap_or_else(|| PathBuf::from(format!("fragment.{FRAGMENT_EXTENSION}")));
        let Some(path) = choose_fragment_save_path(&suggested) else {
            return;
        };
        if let Err(message) = freya_nle_app::fragment::save_fragment(&path, &fragment) {
            show_error_dialog(&message);
            return;
        }
        let status = if report.selection_only {
            format!(
                "{} {} {}",
                localized("Exported", "已导出", "書き出しました："),
                report.clips,
                localized(
                    "selected clip(s) to a fragment",
                    "个选中的片段到片段文件",
                    "件の選択クリップをフラグメントへ"
                )
            )
        } else {
            format!(
                "{} {} {}",
                localized("Exported", "已导出", "書き出しました："),
                report.clips,
                localized(
                    "clip(s) to a fragment",
                    "个片段到片段文件",
                    "件のクリップをフラグメントへ"
                )
            )
        };
        if let Some(main) = self.main.upgrade() {
            main.set_status_text(status.as_str().into());
        }
    }

    pub(super) fn open_project_path(&self, path: &Path, from_launcher: bool) {
        // AviUtl project files are not project documents; opening one means translating it.
        if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("aup"))
        {
            self.open_aup_project_path(path, from_launcher);
            return;
        }
        if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("aup2"))
        {
            self.open_aup2_project_path(path, from_launcher);
            return;
        }
        let result = self.model.borrow_mut().open_project(path);
        match result {
            Ok(project_index) => {
                self.record_recent_project(project_index);
                self.hydrate_audio_plugins();
                self.sync();
                if let Some(main) = self.main.upgrade() {
                    show_preview_window(&main);
                }
                if let Some(timeline) = self.timeline.upgrade() {
                    // Media ids belong to a project. Keeping the selection across a load would let
                    // the panel's Remove button act on whichever entry happens to share the id.
                    timeline.set_selected_media_id(-1);
                    let _ = show_and_redraw(&timeline);
                }
                if from_launcher && let Some(launcher) = self.launcher.upgrade() {
                    let _ = launcher.hide();
                }
                if from_launcher && let Some(recovery) = self.recovery.upgrade() {
                    let _ = recovery.hide();
                }
            }
            Err(message) => show_error_dialog(&message),
        }
    }

    pub(super) fn record_recent_project(&self, project_index: usize) {
        let result = self
            .model
            .borrow()
            .workspace(project_index)
            .map(|workspace| add_recent_project(&mut self.settings.borrow_mut(), workspace));
        if let Some(Err(error)) = result {
            log::warn!(target: "project", "Failed to update recent projects: {error}");
        }
        if let Some(launcher) = self.launcher.upgrade() {
            sync_launcher(&launcher, &self.settings.borrow());
        }
    }

    pub(super) fn sync(&self) {
        if let (Some(main), Some(timeline)) = (self.main.upgrade(), self.timeline.upgrade()) {
            sync_windows(&main, &timeline, &self.model.borrow());
        }
        if let Some(object_settings) = self.object_settings.upgrade() {
            let model = self.model.borrow();
            let effect_catalog = self.effect_catalog.borrow();
            sync_object_settings(&object_settings, &model, &effect_catalog);
            sync_object_catalog(
                &object_settings,
                &model,
                &effect_catalog,
                &self.audio_plugin_catalog.borrow(),
                object_settings.get_effect_filter().as_str(),
                &self.settings.borrow(),
            );
        }
        if let Some(recovery) = self.recovery.upgrade() {
            sync_recovery_window(&recovery, &self.model.borrow());
        }
    }

    pub(super) fn sync_live_settings(&self) {
        let settings = self.settings.borrow();
        // Lowering the zoom limit also has to clamp the viewports of open
        // projects, not just the active window, so a project selected later
        // cannot restore a zoom the new limits no longer allow.
        reconcile_timeline_zoom(&mut self.model.borrow_mut(), &settings);
        let previous_language = current_ui_language();
        let language_changed = match select_bundled_ui_translation(&settings) {
            Ok(language) => language != previous_language,
            Err(error) => {
                log::warn!(target: "ui", "UI translation unavailable: {error}");
                false
            }
        };
        self.preview
            .borrow_mut()
            .decoder
            .set_cache_size_mb(settings.i32_value("cacheSize", 512).clamp(64, 8_192) as usize);
        self.preview.borrow_mut().set_render_settings(
            settings
                .f64_value("previewRenderScale", 1.0)
                .clamp(0.25, 1.0) as f32,
            settings.i32_value("previewMsaaSamples", 0).max(0) as u32,
        );
        // The text parser resolves `<$name>` and `<#name>` from these
        // registrations, and every preview and export plan is built on this
        // thread.
        sync_text_presets(&settings);
        sync_text_palette(&settings);
        if let (Some(main), Some(timeline), Some(object_settings)) = (
            self.main.upgrade(),
            self.timeline.upgrade(),
            self.object_settings.upgrade(),
        ) {
            let merged_before = timeline.get_preview_visible();
            sync_timeline_runtime_settings(&main, &timeline, &object_settings, &settings);
            // Preferences can flip the merged layout too, and that has to move
            // the preview window like the View-menu toggle does. Only a real
            // change reconciles, so an unrelated Apply does not reopen a preview
            // window the user closed.
            if timeline.get_preview_visible() != merged_before {
                // The launcher screen has no workspace to present, so only the
                // flag that decides what a later project open shows is updated.
                if self.model.borrow().launcher_visible() {
                    main.set_merged_workspace(timeline.get_preview_visible());
                } else {
                    sync_workspace_presentation(&main, &timeline);
                }
            }
        }
        let theme_index = system_theme_index(&settings);
        // Native window chrome follows the same choice as the Slint palette, so
        // a light OS appearance cannot leave a light titlebar above dark content.
        let dark = theme_index == 0;
        crate::dialogs::set_native_window_dark(dark);
        apply_theme!(self, launcher, theme_index, dark);
        apply_theme!(self, recovery, theme_index, dark);
        apply_theme!(self, save_confirmation, theme_index, dark);
        apply_theme!(self, mark_note, theme_index, dark);
        apply_theme!(self, backup_history, theme_index, dark);
        apply_theme!(self, main, theme_index, dark);
        apply_theme!(self, timeline, theme_index, dark);
        if language_changed && let Some(window) = self.timeline.upgrade() {
            initialize_timeline_object_catalog(&window, &self.effect_catalog.borrow());
        }
        apply_theme!(self, object_settings, theme_index, dark);
        if language_changed && let Some(window) = self.object_settings.upgrade() {
            let model = self.model.borrow();
            let catalog = self.effect_catalog.borrow();
            sync_object_settings(&window, &model, &catalog);
            sync_object_catalog(
                &window,
                &model,
                &catalog,
                &self.audio_plugin_catalog.borrow(),
                window.get_effect_filter().as_str(),
                &self.settings.borrow(),
            );
        }
        apply_theme!(self, easing, theme_index, dark);
        if language_changed && let Some(window) = self.easing.upgrade() {
            refresh_easing_translations(&window);
        }
        apply_theme!(self, project_settings, theme_index, dark);
        apply_theme!(self, scene_settings, theme_index, dark);
        apply_theme!(self, layer_settings, theme_index, dark);
        apply_theme!(self, system_settings, theme_index, dark);
        apply_theme!(self, export, theme_index, dark);
        if language_changed
            && let Some(window) = self.export.upgrade()
            && !window.get_exporting()
        {
            window.set_progress_label(
                format!("0 / 0 {}", localized("frames", "帧", "フレーム")).into(),
            );
        }
        apply_theme!(self, package_manager, theme_index, dark);
        apply_theme!(self, plugin_permissions, theme_index, dark);
        if language_changed && let Some(window) = self.plugin_permissions.upgrade() {
            sync_plugin_permissions(&window, &settings);
        }
        apply_theme!(self, about, theme_index, dark);
        apply_theme!(self, log_window, theme_index, dark);
        crate::dialogs::apply_info_dialog_theme(theme_index, dark);
    }

    pub(super) fn hydrate_audio_plugins(&self) {
        let result = {
            let catalog = self.audio_plugin_catalog.borrow();
            self.model.borrow_mut().hydrate_audio_plugins(&catalog)
        };
        if result.deferred > 0 {
            log::info!(
                target: "plugin",
                "Audio plugin restore waiting for the current edit to finish for {} plugin(s)",
                result.deferred
            );
        }
        for error in result.errors {
            log::warn!(target: "plugin", "Audio plugin restore warning: {error}");
        }
    }

    pub(super) fn show_recoveries_if_available(&self) {
        let entries = self.model.borrow().recovery_entries();
        if entries.is_empty() {
            return;
        }
        if let Some(recovery) = self.recovery.upgrade() {
            sync_recovery_entries(&recovery, entries);
            recovery.set_error_message(SharedString::new());
            let _ = show_and_redraw(&recovery);
        }
    }

    pub(super) fn hide_all_windows(&self) {
        self.persist_visible_window_geometries();
        crate::dialogs::hide_info_dialog();
        hide_window(&self.timeline);
        hide_window(&self.object_settings);
        hide_window(&self.easing);
        hide_window(&self.project_settings);
        hide_window(&self.scene_settings);
        hide_window(&self.system_settings);
        hide_window(&self.export);
        hide_window(&self.package_manager);
        hide_window(&self.plugin_permissions);
        hide_window(&self.about);
        hide_window(&self.log_window);
        hide_window(&self.launcher);
        hide_window(&self.recovery);
        hide_window(&self.save_confirmation);
        hide_window(&self.main);
    }

    pub(super) fn persist_visible_window_geometries(&self) {
        let mut replacement = self.settings.borrow().snapshot();
        let mut changed = false;
        changed |= insert_visible_window_geometry(&mut replacement, "main", &self.main);
        changed |= insert_visible_window_geometry(&mut replacement, "timeline", &self.timeline);
        changed |= insert_visible_window_geometry(
            &mut replacement,
            "projectSettings",
            &self.project_settings,
        );
        changed |= insert_visible_window_geometry(
            &mut replacement,
            "objectSettings",
            &self.object_settings,
        );
        changed |= insert_visible_window_geometry(
            &mut replacement,
            "systemSettings",
            &self.system_settings,
        );
        changed |= insert_visible_window_geometry(&mut replacement, "about", &self.about);
        changed |= insert_visible_window_geometry(&mut replacement, "logWindow", &self.log_window);
        changed |=
            insert_visible_window_geometry(&mut replacement, "sceneSettings", &self.scene_settings);
        changed |= insert_visible_window_geometry(&mut replacement, "easingConfig", &self.easing);
        changed |= insert_visible_window_geometry(
            &mut replacement,
            "packageManager",
            &self.package_manager,
        );
        if changed && let Err(error) = self.settings.borrow_mut().apply(replacement) {
            log::warn!(target: "ui", "Failed to save window geometries: {error}");
        }
    }
}

/// The usable area of the screen a window currently sits on, together with that
/// screen's scale factor.
///
/// The area is in the screen's own logical pixels, which is the space
/// `editor_layout` works in. A window that has not been mapped yet reports no
/// monitor, which is why the caller has a fallback.
fn monitor_screen(window: &slint::Window) -> Option<(crate::dialogs::WindowGeometry, f32)> {
    window
        .with_winit_window(|window| {
            window.current_monitor().map(|monitor| {
                // winit reports the monitor's scale as `f64`; Slint measures
                // windows in `f32`.
                let monitor_scale = monitor.scale_factor();
                let position = monitor.position().to_logical::<i32>(monitor_scale);
                let size = monitor.size().to_logical::<i32>(monitor_scale);
                (
                    crate::dialogs::WindowGeometry::new(
                        position.x + 12,
                        position.y + 36,
                        (size.width - 24).max(1),
                        (size.height - 100).max(1),
                    ),
                    monitor_scale as f32,
                )
            })
        })
        .flatten()
}

/// Moves and resizes a window to a geometry expressed in `reference_scale`
/// logical pixels.
///
/// Slint measures a window in physical pixels but applies `LogicalPosition` and
/// `LogicalSize` with the scale factor of the window being moved, so a layout
/// computed on one monitor comes out at the wrong size and place on a window
/// that sits on a monitor with a different scale. Converting to physical pixels
/// here - with the one scale the layout was computed at - puts every window in
/// the same coordinate space regardless of where it currently is.
fn apply_window_geometry(
    window: &slint::Window,
    geometry: crate::dialogs::WindowGeometry,
    reference_scale: f32,
) {
    let (position, size) = physical_geometry(geometry, reference_scale);
    window.set_maximized(false);
    window.set_size(size);
    window.set_position(position);
}

/// Converts a geometry measured in `scale` logical pixels into the physical
/// pixels Slint applies directly.
pub(super) fn physical_geometry(
    geometry: crate::dialogs::WindowGeometry,
    scale: f32,
) -> (slint::PhysicalPosition, slint::PhysicalSize) {
    let scale = scale.max(f32::EPSILON);
    (
        slint::PhysicalPosition::new(
            (geometry.x as f32 * scale).round() as i32,
            (geometry.y as f32 * scale).round() as i32,
        ),
        slint::PhysicalSize::new(
            (geometry.width as f32 * scale).round().max(1.0) as u32,
            (geometry.height as f32 * scale).round().max(1.0) as u32,
        ),
    )
}

pub(super) fn editor_layout(
    screen: crate::dialogs::WindowGeometry,
    mode: &str,
) -> [crate::dialogs::WindowGeometry; 3] {
    use crate::dialogs::WindowGeometry;
    // The media sidebar and the tool reminder live inside this window, so its floor has to
    // leave room for a usable timeline above them rather than the old bare-empty layout.
    let timeline_height = (screen.height * if mode == "audio" { 45 } else { 34 } / 100)
        .max(300)
        .min(screen.height);
    let upper_height = (screen.height - timeline_height - 36)
        .max(480)
        .min(screen.height);
    let object_width = (screen.width * if mode == "animation" { 55 } else { 45 } / 100)
        .max(680)
        .min(screen.width);
    let preview_width = (screen.width - object_width - 12)
        .max(480)
        .min(screen.width);
    [
        WindowGeometry::new(screen.x, screen.y, preview_width, upper_height),
        WindowGeometry::new(
            screen.x,
            screen.y + screen.height - timeline_height,
            screen.width,
            timeline_height,
        ),
        WindowGeometry::new(
            screen.x + screen.width - object_width,
            screen.y,
            object_width,
            upper_height,
        ),
    ]
}

pub(super) fn recover_window_geometry(
    current: crate::dialogs::WindowGeometry,
    screen: crate::dialogs::WindowGeometry,
    fallback: crate::dialogs::WindowGeometry,
) -> Option<crate::dialogs::WindowGeometry> {
    let intersects = current.x < screen.x + screen.width
        && current.x + current.width > screen.x
        && current.y < screen.y + screen.height
        && current.y + current.height > screen.y;
    if intersects {
        return None;
    }
    let width = current.width.min(screen.width).max(1);
    let height = current.height.min(screen.height).max(1);
    Some(crate::dialogs::WindowGeometry {
        x: fallback.x.clamp(screen.x, screen.x + screen.width - width),
        y: fallback
            .y
            .clamp(screen.y, screen.y + screen.height - height),
        width,
        height,
        maximized: current.maximized,
    })
}

pub(super) fn sync_launcher(window: &ProjectLauncherWindow, settings: &SettingsStore) {
    let defaults = project_defaults(settings);
    window.set_default_width(SharedString::from(defaults.width.to_string()));
    window.set_default_height(SharedString::from(defaults.height.to_string()));
    window.set_default_fps(SharedString::from(defaults.fps.to_string()));
    window.set_default_sample_rate(SharedString::from(defaults.sample_rate.to_string()));
    let rows = recent_projects(settings)
        .into_iter()
        .map(|project| RecentProjectData {
            name: SharedString::from(project.name),
            path: SharedString::from(project.path),
            details: SharedString::from(format!(
                "{} × {} @ {} fps",
                project.width, project.height, project.fps
            )),
        })
        .collect();
    update_vec_model(&window.get_recent_projects(), rows);
}

fn recent_projects(settings: &SettingsStore) -> Vec<RecentProject> {
    let maximum = settings.i32_value("recentProjectMaxCount", 10).clamp(1, 50) as usize;
    recent_projects_from_value(settings.value("recentProjects"), maximum)
}

pub(super) fn recent_projects_from_value(
    value: Option<&serde_json::Value>,
    maximum: usize,
) -> Vec<RecentProject> {
    value
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| {
            let object = value.as_object()?;
            let path = object.get("path")?.as_str()?;
            if path.trim().is_empty() {
                return None;
            }
            let name = object
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    Path::new(path)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .unwrap_or_else(|| {
                    localized("Untitled Project", "未命名项目", "無題のプロジェクト").to_owned()
                });
            let fps = object
                .get("fps")
                .and_then(serde_json::Value::as_f64)
                .filter(|fps| fps.is_finite() && *fps > 0.0)
                .unwrap_or(60.0);
            Some(RecentProject {
                name,
                path: path.to_owned(),
                width: json_i32(object.get("width"), 1_920).max(1),
                height: json_i32(object.get("height"), 1_080).max(1),
                fps,
            })
        })
        .take(maximum)
        .collect()
}

fn add_recent_project(
    settings: &mut SettingsStore,
    workspace: &WorkspaceModel,
) -> Result<(), String> {
    let Some(path) = workspace.project().path.as_ref() else {
        return Ok(());
    };
    let path = path.display().to_string();
    if path.trim().is_empty() {
        return Ok(());
    }
    let project_settings = workspace.project_settings();
    let name = Path::new(&path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.clone());
    let recent = merge_recent_project(
        recent_projects(settings),
        RecentProject {
            name,
            path,
            width: project_settings.width,
            height: project_settings.height,
            fps: project_settings.fps,
        },
        settings.i32_value("recentProjectMaxCount", 10).clamp(1, 50) as usize,
    );
    let value = recent
        .into_iter()
        .map(|entry| {
            serde_json::json!({
                "name": entry.name,
                "path": entry.path,
                "width": entry.width,
                "height": entry.height,
                "fps": entry.fps,
            })
        })
        .collect::<Vec<_>>();
    let mut replacement = settings.snapshot();
    replacement.insert("recentProjects".to_owned(), serde_json::Value::Array(value));
    settings.apply(replacement)
}

pub(super) fn merge_recent_project(
    mut recent: Vec<RecentProject>,
    project: RecentProject,
    maximum: usize,
) -> Vec<RecentProject> {
    recent.retain(|entry| entry.path != project.path);
    recent.insert(0, project);
    recent.truncate(maximum);
    recent
}

/// The status line a recovery write failure produces.
///
/// The recovery window carries the whole list; the status bar carries the first
/// failure so someone editing when the snapshots stop being written learns about
/// it without opening that window. `main.rs` reports each distinct message once,
/// because the retry loop runs every second and repeats would bury the first one.
pub(super) fn recovery_failure_status(errors: &[String]) -> String {
    let Some(first) = errors.first() else {
        return String::new();
    };
    let prefix = localized(
        "Project recovery failed",
        "项目恢复失败",
        "プロジェクトの復旧に失敗しました",
    );
    match errors.len() {
        1 => format!("{prefix}: {first}"),
        count => format!("{prefix}: {first} (+{})", count - 1),
    }
}

pub(super) fn sync_recovery_window(window: &ProjectRecoveryWindow, model: &ApplicationModel) {
    sync_recovery_entries(window, model.recovery_entries());
}

fn sync_recovery_entries(
    window: &ProjectRecoveryWindow,
    entries: Vec<freya_nle_app::RecoveryEntry>,
) {
    let entries = entries
        .into_iter()
        .map(|entry| {
            let valid = entry.is_valid();
            RecoveryEntryData {
                id: SharedString::from(entry.id),
                name: SharedString::from(if entry.display_name.is_empty() {
                    localized(
                        "Recovered project",
                        "已恢复的项目",
                        "復元されたプロジェクト",
                    )
                    .to_owned()
                } else {
                    entry.display_name
                }),
                saved_at: SharedString::from(entry.saved_at),
                original_project_url: SharedString::from(entry.original_project_url),
                valid,
                error: SharedString::from(entry.error.unwrap_or_default()),
            }
        })
        .collect::<Vec<_>>();
    update_vec_model(&window.get_recoveries(), entries);
}

#[cfg(test)]
mod tests {
    use super::import_notes_report;

    /// Every independent window on `LifecycleUi` must be included when the
    /// theme changes. A window left out keeps the previous theme until the app
    /// restarts (the layer settings dialog stayed dark in a light workspace).
    #[test]
    fn every_lifecycle_window_receives_the_theme_change() {
        let source = include_str!("lifecycle.rs");
        let struct_start = source
            .find("pub(super) struct LifecycleUi {")
            .expect("struct");
        let struct_body = &source[struct_start..];
        let struct_end = struct_body.find("\n}").expect("struct end");
        let mut window_fields = Vec::new();
        for line in struct_body[..struct_end].lines() {
            if let Some(rest) = line.trim().strip_prefix("pub(super) ")
                && let Some((name, _)) = rest.split_once(": slint::Weak<")
            {
                window_fields.push(name.trim().to_owned());
            }
        }
        assert!(window_fields.len() >= 18, "{window_fields:?}");
        let theme_block = source
            .split("let theme_index = system_theme_index(&settings);")
            .nth(1)
            .expect("theme application block");
        let mut themed = Vec::new();
        for line in theme_block.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("apply_theme!(self, ")
                && let Some((name, _)) = rest.split_once(',')
            {
                themed.push(name.trim().to_owned());
            }
        }
        window_fields.sort();
        themed.sort();
        assert_eq!(window_fields, themed);
    }

    #[test]
    fn import_notes_group_repeats_and_keep_the_total() {
        let notes = vec![
            "same note".to_owned(),
            "other note".to_owned(),
            "same note".to_owned(),
        ];
        let text = import_notes_report(&notes);
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains('3'));
        assert_eq!(lines[1], "×2  same note");
        assert_eq!(lines[2], "×1  other note");
    }
}
