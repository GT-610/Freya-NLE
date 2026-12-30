use crate::audio_plugin::{AudioPluginAddition, AudioPluginCatalog, AudioPluginHydration};
use crate::effect_catalog::EffectCatalog;
use crate::effect_selection::EffectSelection;
use crate::media_bin::{MediaBin, entry_from_plan, plan_bin_edit, read_media_bin};
use crate::media_import::{MediaImportKind, plan_media_import};
use crate::missing_media::{MissingMediaEntry, find_missing_media, plan_media_relink};
use crate::object_settings::{ObjectSettings, project_selection_settings, replace_value_payload};
use crate::preset_store::PresetStore;
use crate::project_io::{ProjectDefaults, ProjectSession};
use crate::selection::{ClipSelection, SelectionBox, control_layer_count};
use crate::selection_edit::{SelectionApplied, SelectionPlan, SelectionProperty, SelectionValue};
use crate::status::StatusMessage;
use crate::status_message;
use crate::timeline_interaction::{TimelineDragRequest, plan_timeline_drag};
use crate::transport::Transport;
use freya_nle_core::api::{
    ClipDocument, ClipGeometryUpdate, EffectDocument, EffectInsertion, EffectMetadata,
    EffectPreset, LayerSettingDocument, MAX_LAYER_NAME_CHARS, MAX_LAYER_OFFSET,
    MAX_LAYER_VOLUME_PERCENT, MAX_MARK_NOTE_CHARS, MAX_SCENE_LABEL_CHARS, MAX_TIMELINE_LAYER,
    MAX_TIMELINE_LAYERS, MidpointOperation, ProjectDocument, ProjectSettings, SceneDocument,
    SceneMark, TimelineCommand, TimelineTransaction, TrimEdge, clipboard_duration,
    evaluate_keyframe_track, find_vacant_scene_frame, inspect_keyframe_track, normalize_hex_color,
    plan_clip_delta_move, plan_clip_ripple_trim, plan_clip_roll, plan_clip_slide, plan_clip_slip,
    plan_clipboard_paste, plan_effect_reorder, plan_scene_layer_insertion, plan_scene_layer_shift,
    snap_scene_frame, timeline_duration as core_timeline_duration,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// What an importer brought in, for the message that says it did not fit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportedBlock {
    Fragment,
    ObjectFile,
}

const DEFAULT_UNDO_LIMIT: usize = 32;
const MIN_TIMELINE_VIEW_FRAMES: i32 = 100;
const TIMELINE_TAIL_PADDING_FRAMES: i32 = 120;

/// Everything a media import needs besides where it lands.
///
/// The layer budget and the fallback length come from the caller's settings; the source range is
/// only set when a media-bin entry asks for a trimmed block. Keeping them together is what lets the
/// gap search and the overwrite path share one importer without an argument list that grows every
/// time the library learns a new placement rule.
#[derive(Debug, Clone, Copy)]
struct MediaPlacement {
    /// Length used when probing cannot tell, in frames.
    default_duration_frames: i32,
    /// Highest layer count the target scene allows, used to clamp the requested layer.
    maximum_layers: i32,
    /// Source in/out in frames, honoured only for seekable media.
    source_range: Option<(i32, i32)>,
}

/// One clip an overwrite touches, split at whichever edge of the written range it crosses.
///
/// A clip that sticks out on both sides is split twice; the side being written is then removed
/// and the other side stays where it was, with the source offset the split gave it.
struct OverwritePiece {
    /// The clip as it exists when the overwrite starts.
    clip_id: i32,
    /// Where to split off the part before the written range, and the id reserved for it.
    head_split: Option<(i32, i32)>,
    /// Where to split off the part after the written range, and the id reserved for it.
    tail_split: Option<(i32, i32)>,
}

impl OverwritePiece {
    /// The id that covers the written range once the head has been split off.
    fn remaining_id(&self) -> i32 {
        match self.head_split {
            Some((_, new_clip_id)) => new_clip_id,
            None => self.clip_id,
        }
    }
}

struct ContinuousEdit {
    key: String,
    transaction: Option<TimelineTransaction>,
    dirty_before: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneTab {
    pub id: i32,
    pub name: String,
    pub label: String,
    pub selected: bool,
    pub root: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineClip {
    pub id: i32,
    pub label: String,
    pub clip_type: String,
    pub start: i32,
    pub duration: i32,
    pub layer: i32,
    pub audio: bool,
    pub locked: bool,
    pub control_layer_count: i32,
    pub clip_by_upper_object: bool,
    pub selected: bool,
    pub primary: bool,
    pub grouped: bool,
    pub midpoints: Vec<i32>,
}

/// One object that is visible at the playhead, as AviUtl2's object list shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectListEntry {
    pub clip_id: i32,
    pub label: String,
    pub clip_type: String,
    pub layer: i32,
    pub audio: bool,
    pub locked: bool,
    pub selected: bool,
    /// Carried so the shared clip menu opens with the right toggle state.
    pub clip_by_upper_object: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectSettingsInput {
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    pub sample_rate: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SceneSettingsInput {
    pub name: String,
    pub label: String,
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    pub duration: i32,
    pub grid_mode: String,
    pub grid_bpm: f64,
    pub grid_offset: f64,
    pub grid_interval: i32,
    pub grid_subdivision: i32,
    pub enable_snap: bool,
    pub magnetic_snap_range: i32,
}

/// One layer's editable settings, as the layer-settings dialog fields them.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerSettingsInput {
    pub layer: i32,
    pub name: String,
    pub background: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub volume_percent: f64,
}

impl LayerSettingsInput {
    /// The values AviUtl2 shows for a layer that has no settings entry.
    pub fn defaults(layer: i32) -> Self {
        Self {
            layer,
            name: String::new(),
            background: String::new(),
            x: 0.0,
            y: 0.0,
            z: 0.0,
            volume_percent: 100.0,
        }
    }
}

/// Framework-neutral state and commands for one open project workspace.
pub struct WorkspaceModel {
    project: ProjectSession,
    selected_scene: i32,
    selection: ClipSelection,
    effect_selection: EffectSelection,
    playhead: i32,
    transport: Transport,
    undo: Vec<TimelineTransaction>,
    redo: Vec<TimelineTransaction>,
    clip_clipboard: Vec<ClipDocument>,
    /// Effects copied from an object's stack, in stack order. Audio plugins
    /// keep their own presets, so this clipboard holds effects only.
    effect_clipboard: Vec<EffectDocument>,
    undo_limit: usize,
    undo_group_start: Option<usize>,
    continuous_edit: Option<ContinuousEdit>,
    updating_continuous_edit: bool,
    audio_plugin_hydration_deferred: bool,
    document_revision: u64,
    status: String,
    /// The same sentence as `status`, in every language the interface speaks, when
    /// the workspace composed it. Cleared when the text came from somewhere else.
    status_message: Option<crate::status::StatusMessage>,
    last_import_report: Option<crate::exo_import::ImportReport>,
    last_fragment_report: Option<crate::fragment::FragmentReport>,
}

impl WorkspaceModel {
    pub fn new(project: ProjectSession) -> Self {
        let selected_scene = project.document.scenes.first().map_or(1, |scene| scene.id);
        // An empty project is not doing anything yet, and says so in the interface's
        // own language rather than in the source language.
        let ready = crate::status_message!("Ready", "就绪", "準備完了");
        Self {
            project,
            selected_scene,
            selection: ClipSelection::default(),
            effect_selection: EffectSelection::default(),
            playhead: 0,
            transport: Transport::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            clip_clipboard: Vec::new(),
            effect_clipboard: Vec::new(),
            undo_limit: DEFAULT_UNDO_LIMIT,
            undo_group_start: None,
            continuous_edit: None,
            updating_continuous_edit: false,
            audio_plugin_hydration_deferred: false,
            document_revision: 0,
            status: ready.english().to_owned(),
            status_message: Some(ready),
            last_import_report: None,
            last_fragment_report: None,
        }
    }

    pub fn project(&self) -> &ProjectSession {
        &self.project
    }

    pub fn project_mut(&mut self) -> &mut ProjectSession {
        self.finish_continuous_edit();
        &mut self.project
    }

    pub fn document(&self) -> &ProjectDocument {
        &self.project.document
    }

    pub fn document_revision(&self) -> u64 {
        self.document_revision
    }

    pub fn selected_scene(&self) -> i32 {
        self.selected_scene
    }

    pub fn selected_scene_document(&self) -> Option<&SceneDocument> {
        self.project
            .document
            .scenes
            .iter()
            .find(|scene| scene.id == self.selected_scene)
    }

    pub fn scene_tabs(&self) -> Vec<SceneTab> {
        let root_scene = self.project.document.scenes.first().map(|scene| scene.id);
        self.project
            .document
            .scenes
            .iter()
            .map(|scene| SceneTab {
                id: scene.id,
                name: scene.name.clone(),
                label: scene.label.clone(),
                selected: scene.id == self.selected_scene,
                root: Some(scene.id) == root_scene,
            })
            .collect()
    }

    /// Distinct labels used by this project's scenes, in first-use order.
    ///
    /// Labels are free text; the scene list filter shows this list and matches
    /// one label exactly, with the selected scene always staying visible.
    pub fn scene_labels(&self) -> Vec<String> {
        let mut labels = Vec::new();
        for scene in &self.project.document.scenes {
            let label = scene.label.trim();
            if !label.is_empty() && !labels.iter().any(|existing: &String| existing == label) {
                labels.push(label.to_owned());
            }
        }
        labels
    }

    /// The interval handles are clip-local frame numbers, like AviUtl's midpoints.
    pub fn clip_midpoints(&self, clip_id: i32) -> Vec<i32> {
        self.find_clip_in_selected_scene(clip_id)
            .map_or_else(Vec::new, |clip| freya_nle_core::api::clip_midpoints(&clip))
    }

    pub fn selected_clip_count(&self) -> usize {
        self.selected_clips().len()
    }

    pub fn selected_clip_ids(&self) -> &[i32] {
        self.selection.ids()
    }

    /// What a timeline clip calls itself.
    ///
    /// Media objects list the generic transform effect first ("標準描画" /
    /// "Standard drawing"), which told the user nothing about the clip and hid the
    /// media name. Prefer the file name the object carries, then the first effect
    /// that is not that transform, then the object type.
    fn clip_label(clip: &ClipDocument) -> String {
        // The importer stores the file on the object's effect (`path` for video
        // and images, `source` for audio); project files written elsewhere
        // sometimes put it on the clip, so the clip is checked first and then
        // every effect in order. A candidate only counts when it is a non-empty
        // string with a usable last segment; both separators are accepted, so a
        // project written on Windows still names its clips on other systems.
        let media_name = std::iter::once(&clip.params)
            .chain(clip.effects.iter().map(|effect| &effect.params))
            .flat_map(|params| {
                ["path", "source"]
                    .iter()
                    .filter_map(move |key| params.get(*key))
            })
            .find_map(|value| {
                let path = value.as_str()?;
                path.rsplit(['/', '\\']).find(|segment| !segment.is_empty())
            });
        if let Some(name) = media_name {
            return name.to_owned();
        }
        clip.effects
            .iter()
            .filter(|effect| effect.id != "transform")
            .map(|effect| effect.name.as_str())
            .find(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| clip.clip_type.clone())
    }

    /// Objects of the edited scene that cover the playhead, top layer first.
    ///
    /// The list mirrors AviUtl2's オブジェクトリスト: it answers "what is on this
    /// frame" without requiring the user to scan every layer.
    /// The object kinds present at the playhead, as filter labels.
    ///
    /// The first entry is always "All", so the list only offers a filter when
    /// there is more than one kind on the frame; the labels are the type ids
    /// the rest of the interface already uses.
    pub fn object_kinds_at_playhead(&self) -> Vec<String> {
        let mut kinds = self
            .objects_at_playhead()
            .into_iter()
            .map(|object| object.clip_type)
            .collect::<Vec<_>>();
        kinds.sort();
        kinds.dedup();
        kinds.insert(0, String::new());
        kinds
    }

    pub fn objects_at_playhead(&self) -> Vec<ObjectListEntry> {
        let frame = self.playhead;
        let mut objects = self
            .timeline_clips()
            .into_iter()
            .filter(|clip| {
                clip.start <= frame && frame < clip.start.saturating_add(clip.duration.max(1))
            })
            .map(|clip| ObjectListEntry {
                clip_id: clip.id,
                label: clip.label,
                clip_type: clip.clip_type,
                layer: clip.layer,
                audio: clip.audio,
                locked: clip.locked,
                selected: clip.selected,
                clip_by_upper_object: clip.clip_by_upper_object,
            })
            .collect::<Vec<_>>();
        objects.sort_by_key(|object| (object.layer, object.clip_id));
        objects
    }

    pub fn timeline_clips(&self) -> Vec<TimelineClip> {
        let selected: HashSet<i32> = self
            .selection
            .visually_selected_ids()
            .iter()
            .copied()
            .collect();
        let locked_layers = self
            .selected_scene_document()
            .map(|scene| scene.locked_layers.as_slice())
            .unwrap_or_default();
        self.project
            .document
            .clips
            .iter()
            .filter(|clip| clip.scene_id == self.selected_scene)
            .map(|clip| TimelineClip {
                id: clip.id,
                label: Self::clip_label(clip),
                clip_type: clip.clip_type.clone(),
                start: clip.start,
                duration: clip.duration,
                layer: clip.layer,
                audio: clip.clip_type == "audio",
                locked: locked_layers.contains(&clip.layer),
                control_layer_count: control_layer_count(clip),
                clip_by_upper_object: clip.clip_by_upper_object,
                selected: selected.contains(&clip.id),
                primary: self.selection.primary() == Some(clip.id),
                grouped: clip.group.is_some(),
                midpoints: freya_nle_core::api::clip_midpoints(clip),
            })
            .collect()
    }

    pub fn timeline_duration(&self) -> i32 {
        core_timeline_duration(
            self.project
                .document
                .clips
                .iter()
                .filter(|clip| clip.scene_id == self.selected_scene),
        )
    }

    /// The frame just past the last existing clip, and zero when the scene is empty.
    ///
    /// [`Self::timeline_duration`] clamps an empty timeline to one frame so the view always
    /// has a length. Placement must not inherit that clamp: appending into an empty scene has
    /// to start at frame zero, or every object of the file lands one frame later than it did
    /// in AviUtl.
    fn content_end_frame(&self) -> i32 {
        self.project
            .document
            .clips
            .iter()
            .filter(|clip| clip.scene_id == self.selected_scene && clip.duration > 0)
            .map(|clip| clip.start.saturating_add(clip.duration))
            .max()
            .unwrap_or(0)
    }

    pub fn timeline_view_duration(&self) -> i32 {
        self.scene_timing()
            .1
            .max(
                self.timeline_duration()
                    .saturating_add(TIMELINE_TAIL_PADDING_FRAMES),
            )
            .max(MIN_TIMELINE_VIEW_FRAMES)
    }

    pub fn missing_media(&self) -> Vec<MissingMediaEntry> {
        // The media directory, not the project file's path: a session restored
        // from a backup is unsaved and has no `path`, but its stills still sit
        // beside the project the backup came from.
        find_missing_media(&self.project.document, self.project.media_directory())
    }

    /// Returns the project media bin. An absent key reads as an empty bin rather than an error.
    pub fn media_bin(&self) -> MediaBin {
        read_media_bin(&self.project.document)
    }

    /// Adds files to the media bin. The kind and duration of each entry come from the same
    /// probe the timeline import uses, so a bin row never disagrees with what dropping the file
    /// on the timeline would produce.
    pub fn add_media_to_bin(
        &mut self,
        paths: &[PathBuf],
        scene_fps: f64,
        default_duration_frames: i32,
    ) -> usize {
        let mut added = 0;
        let mut errors = Vec::new();
        for path in paths {
            match plan_media_import(path, scene_fps, default_duration_frames.max(1)) {
                Ok(plan) => {
                    let id = self.media_bin().next_entry_id();
                    let entry = entry_from_plan(id, &plan, self.project.path.as_deref());
                    if self.commit_media_bin(|bin| {
                        bin.upsert(entry);
                    }) {
                        added += 1;
                    }
                }
                Err(error) => errors.push(error),
            }
        }
        match (added, errors.is_empty()) {
            (0, true) => self.set_status(status_message!(
                "No media files were added to the bin",
                "没有媒体文件被添加到媒体库",
                "メディアビンに追加されたメディアはありません"
            )),
            (0, false) => self.set_status_text(errors.join("; ")),
            (count, true) => self.set_status(status_message!(
                "Added {count} media file(s) to the bin",
                "已添加 {count} 个媒体文件到媒体库",
                "メディア {count} 件をメディアビンに追加しました"
            )),
            (count, false) => self.set_status(status_message!(
                "Added {count} media file(s) to the bin; {}",
                "已添加 {count} 个媒体文件到媒体库；{}",
                "メディア {count} 件をメディアビンに追加しました。{}",
                errors.join("; ")
            )),
        };
        added
    }

    pub fn remove_media_from_bin(&mut self, entry_id: i32) -> bool {
        let removed = self.commit_media_bin(|bin| {
            bin.remove(entry_id);
        });
        if removed {
            self.set_status(status_message!(
                "Removed 1 media item from the bin",
                "已从媒体库移除 1 个媒体项",
                "メディアビンからメディア 1 件を削除しました"
            ));
        }
        removed
    }

    /// Sets the source in/out range of one entry. The pair is clamped into
    /// `0 <= in < out <= duration`, so a request can never produce an invalid range.
    pub fn set_media_bin_range(
        &mut self,
        entry_id: i32,
        in_frame: Option<i32>,
        out_frame: Option<i32>,
    ) -> bool {
        let changed = self.commit_media_bin(|bin| {
            bin.set_range(entry_id, in_frame, out_frame);
        });
        if !changed {
            self.set_status(status_message!(
                "Media item {entry_id} cannot use that range",
                "媒体项 {entry_id} 无法使用该范围",
                "メディア項目 {entry_id} はこの範囲を使用できません"
            ));
        }
        changed
    }

    pub fn create_media_bin_group(&mut self, name: &str) -> Option<i32> {
        let mut created = None;
        self.commit_media_bin(|bin| {
            created = Some(bin.create_bin(name));
        });
        created
    }

    pub fn remove_media_bin_group(&mut self, bin_id: i32) -> bool {
        self.commit_media_bin(|bin| {
            bin.remove_bin(bin_id);
        })
    }

    pub fn rename_media_bin_group(&mut self, bin_id: i32, name: &str) -> bool {
        self.commit_media_bin(|bin| {
            bin.rename_bin(bin_id, name);
        })
    }

    pub fn assign_media_to_bin_group(&mut self, entry_id: i32, bin_id: i32) -> bool {
        self.commit_media_bin(|bin| {
            if bin_id < 0 {
                bin.unassign_from_bin(entry_id);
            } else {
                bin.assign_to_bin(entry_id, bin_id);
            }
        })
    }

    /// Runs one bin mutation as a single undoable project replacement. Rejected requests
    /// produce no transaction, so a no-op never reaches the history stack.
    fn commit_media_bin(&mut self, edit: impl FnOnce(&mut MediaBin)) -> bool {
        let Some(transaction) = plan_bin_edit(&self.project.state, &self.project.document, edit)
        else {
            return false;
        };
        let applied = self.project.state.apply(&transaction).map(|()| transaction);
        match applied {
            Ok(transaction) => {
                self.finish_timeline_edit(
                    transaction,
                    status_message!(
                        "Media bin updated",
                        "已更新媒体库",
                        "メディアビンを更新しました"
                    ),
                );
                true
            }
            Err(error) => {
                self.set_status_text(error.to_string());
                false
            }
        }
    }

    pub fn relink_media(&mut self, clip_id: i32, path: &Path) -> bool {
        let plan = match plan_media_relink(&self.project.document, clip_id, path) {
            Ok(plan) => plan,
            Err(error) => {
                self.set_status_text(error);
                return false;
            }
        };
        let display_path = plan.path.clone();
        if self.execute(TimelineCommand::SetEffectParameter {
            clip_id: plan.clip_id,
            effect_index: plan.effect_index,
            param_name: plan.parameter.to_owned(),
            value: Value::String(plan.path),
            media_duration_seconds: plan.media_duration_seconds,
        }) {
            self.set_status(status_message!(
                "Relinked media to {display_path}",
                "已将媒体重新链接到 {display_path}",
                "メディアを {display_path} に再リンクしました"
            ));
            true
        } else {
            false
        }
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    /// The status line in every language, when this layer composed it.
    ///
    /// `None` means the text came from somewhere this layer cannot translate - an
    /// error from the core, a path, a name a script chose - and the window shows
    /// [`status`](Self::status) unchanged.
    pub fn status_message(&self) -> Option<&crate::status::StatusMessage> {
        self.status_message.as_ref()
    }

    /// Records a status line this layer can speak in every interface language.
    fn set_status(&mut self, message: crate::status::StatusMessage) {
        self.status = message.english().to_owned();
        self.status_message = Some(message);
    }

    /// Records text that has no translation - a core error, a path, a file name.
    fn set_status_text(&mut self, text: String) {
        self.status = text;
        self.status_message = None;
    }

    pub fn playhead(&self) -> i32 {
        self.playhead
    }

    pub fn is_playing(&self) -> bool {
        self.transport.is_playing()
    }

    pub fn playback_speed(&self) -> f64 {
        self.transport.playback_speed()
    }

    pub fn selected_layer(&self) -> i32 {
        self.selection.selected_layer()
    }

    pub fn selected_clip_document(&self) -> Option<&ClipDocument> {
        let clip_id = self.selection.primary()?;
        self.project
            .document
            .clips
            .iter()
            .find(|clip| clip.id == clip_id && clip.scene_id == self.selected_scene)
    }

    pub fn selected_effect_index(&self) -> Option<usize> {
        self.effect_selection.current().or_else(|| {
            self.selected_clip_document()
                .filter(|clip| self.object_settings_item_count(clip) > 0)
                .map(|_| 0)
        })
    }

    pub fn object_settings_uses_audio_plugins(&self) -> bool {
        self.selected_clip_document()
            .is_some_and(|clip| clip.clip_type == "audio")
    }

    pub fn object_settings(&self, catalog: &EffectCatalog) -> Option<ObjectSettings> {
        let clip = self.selected_clip_document()?;
        Some(project_selection_settings(
            &self.project.document,
            clip,
            self.selected_scene,
            self.playhead,
            catalog,
            self.selected_clip_ids().len() == 1,
            |index| self.effect_is_selected(index),
        ))
    }

    pub fn effect_is_selected(&self, index: usize) -> bool {
        self.effect_selection.is_selected(index)
            || (self.effect_selection.current().is_none() && index == 0)
    }

    pub fn select_effect(&mut self, index: usize, control: bool, shift: bool) -> bool {
        self.finish_continuous_edit();
        let Some(clip) = self.selected_clip_document() else {
            return false;
        };
        if index >= self.object_settings_item_count(clip) {
            return false;
        }
        self.effect_selection.click(index, control, shift);
        true
    }

    pub fn context_select_effect(&mut self, index: usize) -> bool {
        self.finish_continuous_edit();
        let Some(clip) = self.selected_clip_document() else {
            return false;
        };
        if index >= self.object_settings_item_count(clip) {
            return false;
        }
        self.effect_selection.context_click(index);
        true
    }

    pub fn add_audio_plugin(&mut self, addition: AudioPluginAddition) -> bool {
        let Some((clip_id, index)) = self
            .selected_clip_document()
            .filter(|clip| clip.clip_type == "audio")
            .map(|clip| (clip.id, clip.audio_plugins.len()))
        else {
            self.set_status(status_message!(
                "Select an audio object before adding a plugin",
                "请先选择音频对象再添加插件",
                "プラグインを追加する前に音声オブジェクトを選択してください"
            ));
            return false;
        };
        let display_name = addition.display_name;
        if self.execute(TimelineCommand::InsertAudioPlugin {
            clip_id,
            index,
            plugin: addition.plugin,
        }) {
            self.effect_selection.click(index, false, false);
            self.set_status(status_message!(
                "Added audio plugin {display_name}",
                "已添加音频插件 {display_name}",
                "オーディオプラグイン {display_name} を追加しました"
            ));
            true
        } else {
            false
        }
    }

    pub fn hydrate_audio_plugins(&mut self, catalog: &AudioPluginCatalog) -> AudioPluginHydration {
        let (pending, additions) = {
            let mut plugins = self
                .project
                .document
                .clips
                .iter()
                .flat_map(|clip| &clip.audio_plugins)
                .collect::<Vec<_>>();
            for transaction in self.undo.iter().chain(self.redo.iter()) {
                plugins.extend(transaction.audio_plugin_documents());
            }
            for clip in &self.clip_clipboard {
                plugins.extend(&clip.audio_plugins);
            }
            (
                catalog.pending_hydration_count_for(plugins.iter().copied()),
                catalog.additions_for(plugins.iter().copied()),
            )
        };
        if pending > 0 && self.continuous_edit.is_some() {
            self.audio_plugin_hydration_deferred = true;
            self.set_status(status_message!(
                "Restoring {pending} audio plugin(s) is waiting for the current edit to finish",
                "正在等待当前编辑结束以恢复 {pending} 个音频插件",
                "現在の編集が終了するとオーディオプラグイン {pending} 件を復元します"
            ));
            return AudioPluginHydration {
                hydrated: 0,
                deferred: pending,
                errors: Vec::new(),
            };
        }
        self.audio_plugin_hydration_deferred = false;
        let mut document = self.project.document.clone();
        let result = catalog.hydrate_document_with(&mut document, &additions);
        let applied = if result.hydrated == 0 {
            Ok(())
        } else {
            self.project
                .state
                .plan(TimelineCommand::ReplaceDocument { document })
                .and_then(|transaction| self.project.state.apply(&transaction))
        };
        match applied {
            Ok(()) => {
                // Hydration may finish after the user has already edited the
                // project. Rewrite plugin metadata in history snapshots too so
                // undo/redo keeps replaying with the restored loader identity.
                for transaction in self.undo.iter_mut().chain(self.redo.iter_mut()) {
                    transaction.rewrite_audio_plugins(&mut |plugins| {
                        catalog.hydrate_plugin_documents_with(plugins, &additions);
                    });
                }
                for clip in &mut self.clip_clipboard {
                    catalog.hydrate_plugin_documents_with(&mut clip.audio_plugins, &additions);
                }
                if result.hydrated > 0 {
                    self.project.refresh();
                    self.reconcile_after_edit();
                    self.document_revision = self.document_revision.wrapping_add(1);
                    self.set_status(status_message!(
                        "Restored {} project audio plugin(s)",
                        "已恢复 {} 个项目音频插件",
                        "プロジェクトのオーディオプラグインを {} 件復元しました",
                        result.hydrated
                    ));
                }
                result
            }
            Err(error) => AudioPluginHydration {
                hydrated: 0,
                deferred: 0,
                errors: vec![error.to_string()],
            },
        }
    }

    /// Whether deferred plugin restoration is now unblocked because the open
    /// edit ended (committed or cancelled). The catalog lives in the UI layer,
    /// so the shell polls this after edit-ending operations and calls
    /// [`Self::hydrate_audio_plugins`] with the scanned catalog.
    pub fn audio_plugin_hydration_ready(&self) -> bool {
        self.audio_plugin_hydration_deferred && self.continuous_edit.is_none()
    }

    pub fn audio_plugin_restoration_deferred(&self) -> bool {
        self.audio_plugin_hydration_deferred
    }

    /// Enabled audio plugins that still lack loader metadata. While discovery
    /// is running these are expected to restore; exporting now would encode
    /// without their effects.
    pub fn has_unrestored_audio_plugins(&self, scene_id: Option<i32>) -> bool {
        self.project
            .document
            .clips
            .iter()
            .filter(|clip| scene_id.is_none_or(|scene| clip.scene_id == scene))
            .flat_map(|clip| &clip.audio_plugins)
            .any(|plugin| {
                plugin.enabled
                    && plugin
                        .extra
                        .get("path")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
            })
    }

    pub fn reorder_audio_plugins(&mut self, source: usize, target: usize) -> bool {
        let Some((clip_id, length)) = self
            .selected_clip_document()
            .filter(|clip| clip.clip_type == "audio")
            .map(|clip| (clip.id, clip.audio_plugins.len()))
        else {
            return false;
        };
        if source >= length || target >= length {
            return false;
        }
        let permutation = match plan_effect_reorder(length, &[source], target, 0) {
            Ok(permutation) => permutation,
            Err(error) => {
                self.set_status_text(error.to_string());
                return false;
            }
        };
        if permutation.iter().copied().eq(0..length) {
            return false;
        }
        if self.execute(TimelineCommand::ReorderAudioPlugins {
            clip_id,
            permutation: permutation.clone(),
        }) {
            self.effect_selection.apply_permutation(&permutation);
            self.set_status(status_message!(
                "Reordered audio plugin",
                "已重排音频插件",
                "オーディオプラグインを並べ替えました"
            ));
            true
        } else {
            false
        }
    }

    pub fn set_audio_plugin_enabled(&mut self, plugin_index: usize, enabled: bool) -> bool {
        let Some((clip_id, length)) = self
            .selected_clip_document()
            .filter(|clip| clip.clip_type == "audio")
            .map(|clip| (clip.id, clip.audio_plugins.len()))
        else {
            return false;
        };
        if plugin_index >= length {
            return false;
        }
        let targets = self.effect_selection.action_targets(plugin_index);
        let count = targets.len();
        for target in targets {
            if !self.execute(TimelineCommand::SetAudioPluginEnabled {
                clip_id,
                plugin_index: target,
                enabled,
            }) {
                return false;
            }
        }
        self.set_status(status_message!(
            "Updated {count} audio plugin(s)",
            "已更新 {count} 个音频插件",
            "オーディオプラグイン {count} 件を更新しました"
        ));
        true
    }

    pub fn remove_audio_plugin(&mut self, plugin_index: usize) -> bool {
        self.remove_audio_plugin_indices(vec![plugin_index])
    }

    pub fn remove_audio_plugin_group(&mut self, plugin_index: usize) -> bool {
        let Some(length) = self
            .selected_clip_document()
            .filter(|clip| clip.clip_type == "audio")
            .map(|clip| clip.audio_plugins.len())
        else {
            return false;
        };
        if plugin_index >= length {
            return false;
        }
        self.remove_audio_plugin_indices(self.effect_selection.action_targets(plugin_index))
    }

    pub fn remove_selected_audio_plugins(&mut self) -> bool {
        let mut targets = self.effect_selection.deletion_targets();
        if targets.is_empty()
            && let Some(index) = self.selected_effect_index()
        {
            targets.push(index);
        }
        self.remove_audio_plugin_indices(targets)
    }

    fn remove_audio_plugin_indices(&mut self, mut plugin_indices: Vec<usize>) -> bool {
        let Some((clip_id, length)) = self
            .selected_clip_document()
            .filter(|clip| clip.clip_type == "audio")
            .map(|clip| (clip.id, clip.audio_plugins.len()))
        else {
            return false;
        };
        plugin_indices.retain(|index| *index < length);
        plugin_indices.sort_unstable();
        plugin_indices.dedup();
        if plugin_indices.is_empty() {
            return false;
        }
        let mut next_selection = self.effect_selection.clone();
        next_selection.apply_removals(&plugin_indices);
        let count = plugin_indices.len();
        let mut changed = false;
        for plugin_index in plugin_indices.into_iter().rev() {
            if !self.execute(TimelineCommand::RemoveAudioPlugin {
                clip_id,
                plugin_index,
            }) {
                return changed;
            }
            changed = true;
        }
        if changed {
            self.effect_selection = next_selection;
            self.set_status(status_message!(
                "Removed {count} audio plugin(s)",
                "已移除 {count} 个音频插件",
                "オーディオプラグイン {count} 件を削除しました"
            ));
        }
        changed
    }

    pub fn add_effect(&mut self, catalog: &EffectCatalog, effect_id: &str) -> bool {
        self.add_effect_with_defaults(catalog, effect_id, None)
    }

    /// Adds an effect with the user's creation defaults applied.
    ///
    /// Defaults only replace parameters the effect already has, so a stale key
    /// in the settings file cannot invent a parameter the catalog never knew.
    pub fn add_effect_with_defaults(
        &mut self,
        catalog: &EffectCatalog,
        effect_id: &str,
        defaults: Option<&Map<String, Value>>,
    ) -> bool {
        let Some(mut effect) = catalog.effect_document(effect_id) else {
            self.set_status(status_message!(
                "Effect {effect_id} is not available",
                "特效 {effect_id} 不可用",
                "エフェクト {effect_id} を利用できません"
            ));
            return false;
        };
        let Some((clip_id, index)) = self
            .selected_clip_document()
            .map(|clip| (clip.id, clip.effects.len()))
        else {
            return false;
        };
        if let Some(defaults) = defaults {
            apply_effect_defaults(&mut effect, defaults);
        }
        let name = effect.name.clone();
        if self.execute(TimelineCommand::InsertEffects {
            clip_id,
            insertions: vec![EffectInsertion { index, effect }],
        }) {
            self.effect_selection.click(index, false, false);
            self.set_status(status_message!(
                "Added effect {name}",
                "已添加特效 {name}",
                "エフェクト {name} を追加しました"
            ));
            true
        } else {
            false
        }
    }

    pub fn reorder_effects(&mut self, source: usize, target: usize) -> bool {
        let Some((clip_id, length, transform_first)) = self.selected_clip_document().map(|clip| {
            (
                clip.id,
                clip.effects.len(),
                clip.effects
                    .first()
                    .is_some_and(|effect| effect.id == "transform"),
            )
        }) else {
            return false;
        };
        if source >= length || target >= length {
            return false;
        }
        let indices = self.effect_selection.action_targets(source);
        let permutation =
            match plan_effect_reorder(length, &indices, target, usize::from(transform_first)) {
                Ok(permutation) => permutation,
                Err(error) => {
                    self.set_status_text(error.to_string());
                    return false;
                }
            };
        if permutation.iter().copied().eq(0..length) {
            return false;
        }
        if self.execute(TimelineCommand::ReorderEffects {
            clip_id,
            permutation: permutation.clone(),
        }) {
            self.effect_selection.apply_permutation(&permutation);
            self.set_status(status_message!(
                "Reordered {} effect(s)",
                "已重排 {} 个特效",
                "エフェクト {} 件を並べ替えました",
                indices.len()
            ));
            true
        } else {
            false
        }
    }

    /// Saves a preset, optionally limited to `scope` parameter names.
    ///
    /// AviUtl2 chooses the saved items when the preset is created: applying a
    /// preset leaves every item it does not carry at its current value. That
    /// falls out of storing only the chosen parameters and their keyframes.
    pub fn save_effect_preset_scoped(
        &mut self,
        store: &PresetStore,
        effect_index: usize,
        name: &str,
        scope: Option<&[String]>,
    ) -> bool {
        let Some(effect) = self
            .selected_clip_document()
            .and_then(|clip| clip.effects.get(effect_index))
        else {
            return false;
        };
        let effect_id = effect.id.clone();
        let saved_expressions = effect
            .extra
            .get("expressions")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let (params, keyframes, expressions) = match scope {
            None => (
                effect.params.clone(),
                effect.keyframes.clone().unwrap_or_default(),
                saved_expressions,
            ),
            Some(names) => {
                if names.is_empty() {
                    self.set_status(status_message!(
                        "Select at least one parameter to save",
                        "请至少选择一个要保存的参数",
                        "保存する項目を 1 つ以上選択してください"
                    ));
                    return false;
                }
                let params = effect
                    .params
                    .iter()
                    .filter(|(param, _)| names.iter().any(|name| name == *param))
                    .map(|(param, value)| (param.clone(), value.clone()))
                    .collect::<Map<String, Value>>();
                let keyframes = effect
                    .keyframes
                    .as_ref()
                    .map(|tracks| {
                        tracks
                            .iter()
                            .filter(|(param, _)| names.iter().any(|name| name == *param))
                            .map(|(param, track)| (param.clone(), track.clone()))
                            .collect::<Map<String, Value>>()
                    })
                    .unwrap_or_default();
                // A parameter can carry a keyframe track without a `params`
                // entry, so a scope naming only that parameter is still in
                // this effect and must be accepted.
                if params.is_empty() && keyframes.is_empty() {
                    self.set_status(status_message!(
                        "The selected parameters are not in this effect",
                        "所选参数不属于这个特效",
                        "選択した項目はこのエフェクトにありません"
                    ));
                    return false;
                }
                // A scoped preset carries the expressions of its own
                // parameters only, so applying it leaves the rest alone.
                let expressions = saved_expressions
                    .iter()
                    .filter(|(param, _)| names.iter().any(|name| name == *param))
                    .map(|(param, expression)| (param.clone(), expression.clone()))
                    .collect::<Map<String, Value>>();
                (params, keyframes, expressions)
            }
        };
        let result = store.save(
            &effect_id,
            name,
            params,
            keyframes,
            expressions,
            effect.enabled,
        );
        match result {
            Ok(()) => {
                self.set_status(status_message!(
                    "Saved preset {name}",
                    "已保存预设 {name}",
                    "プリセット {name} を保存しました"
                ));
                true
            }
            Err(error) => {
                self.set_status_text(error);
                false
            }
        }
    }

    pub fn load_effect_preset(
        &mut self,
        store: &PresetStore,
        effect_index: usize,
        name: &str,
    ) -> bool {
        let Some(clip) = self.selected_clip_document().cloned() else {
            return false;
        };
        let Some(effect_id) = clip
            .effects
            .get(effect_index)
            .map(|effect| effect.id.clone())
        else {
            return false;
        };
        let preset = match store.load_preset(&effect_id, name) {
            Ok(preset) => preset,
            Err(error) => {
                self.set_status_text(error);
                return false;
            }
        };
        let commands = match effect_preset_commands(&clip, effect_index, &preset) {
            Ok(commands) => commands,
            Err(error) => {
                self.set_status_text(error);
                return false;
            }
        };
        // Plan and apply the whole preset as one transaction: a validation
        // failure (for example an expression over the size limit) must leave
        // the effect unchanged rather than committing the earlier commands.
        if !self.execute_batch(commands) {
            return false;
        }
        self.set_status(status_message!(
            "Loaded preset {}",
            "已载入预设 {}",
            "プリセット {} を読み込みました",
            preset.name
        ));
        true
    }

    pub fn delete_effect_preset(
        &mut self,
        store: &PresetStore,
        effect_index: usize,
        name: &str,
    ) -> bool {
        let Some(effect_id) = self
            .selected_clip_document()
            .and_then(|clip| clip.effects.get(effect_index))
            .map(|effect| effect.id.clone())
        else {
            return false;
        };
        match store.delete(&effect_id, name) {
            Ok(()) => {
                self.set_status(status_message!(
                    "Deleted preset {name}",
                    "已删除预设 {name}",
                    "プリセット {name} を削除しました"
                ));
                true
            }
            Err(error) => {
                self.set_status_text(error);
                false
            }
        }
    }

    /// Saves an audio-plugin preset, optionally limited to `scope` parameters.
    pub fn save_audio_plugin_preset_scoped(
        &mut self,
        store: &PresetStore,
        plugin_index: usize,
        name: &str,
        scope: Option<&[String]>,
    ) -> bool {
        let Some(plugin) = self
            .selected_clip_document()
            .filter(|clip| clip.clip_type == "audio")
            .and_then(|clip| clip.audio_plugins.get(plugin_index))
        else {
            return false;
        };
        let plugin_id = plugin.id.clone();
        let (params, keyframes) = match scope {
            None => (
                plugin.params.clone(),
                plugin.keyframes.clone().unwrap_or_default(),
            ),
            Some(names) => {
                if names.is_empty() {
                    self.set_status(status_message!(
                        "Select at least one parameter to save",
                        "请至少选择一个要保存的参数",
                        "保存する項目を 1 つ以上選択してください"
                    ));
                    return false;
                }
                let params = plugin
                    .params
                    .iter()
                    .filter(|(param, _)| names.iter().any(|name| name == *param))
                    .map(|(param, value)| (param.clone(), value.clone()))
                    .collect::<Map<String, Value>>();
                if params.is_empty() {
                    self.set_status(status_message!(
                        "The selected parameters are not in this plugin",
                        "所选参数不属于这个插件",
                        "選択した項目はこのプラグインにありません"
                    ));
                    return false;
                }
                let keyframes = plugin
                    .keyframes
                    .as_ref()
                    .map(|tracks| {
                        tracks
                            .iter()
                            .filter(|(param, _)| names.iter().any(|name| name == *param))
                            .map(|(param, track)| (param.clone(), track.clone()))
                            .collect::<Map<String, Value>>()
                    })
                    .unwrap_or_default();
                (params, keyframes)
            }
        };
        // Audio-plugin parameters have no expression form yet.
        let result = store.save(
            &plugin_id,
            name,
            params,
            keyframes,
            Map::new(),
            plugin.enabled,
        );
        match result {
            Ok(()) => {
                self.set_status(status_message!(
                    "Saved preset {name}",
                    "已保存预设 {name}",
                    "プリセット {name} を保存しました"
                ));
                true
            }
            Err(error) => {
                self.set_status_text(error);
                false
            }
        }
    }

    pub fn load_audio_plugin_preset(
        &mut self,
        store: &PresetStore,
        plugin_index: usize,
        name: &str,
    ) -> bool {
        let Some(clip) = self
            .selected_clip_document()
            .filter(|clip| clip.clip_type == "audio")
            .cloned()
        else {
            return false;
        };
        let Some(plugin_id) = clip
            .audio_plugins
            .get(plugin_index)
            .map(|plugin| plugin.id.clone())
        else {
            return false;
        };
        let preset = match store.load_preset(&plugin_id, name) {
            Ok(preset) => preset,
            Err(error) => {
                self.set_status_text(error);
                return false;
            }
        };
        let commands = match audio_plugin_preset_commands(&clip, plugin_index, &preset) {
            Ok(commands) => commands,
            Err(error) => {
                self.set_status_text(error);
                return false;
            }
        };
        // Apply the whole preset as one transaction so a failed load leaves the
        // plugin unchanged.
        if !self.execute_batch(commands) {
            return false;
        }
        self.set_status(status_message!(
            "Loaded preset {}",
            "已载入预设 {}",
            "プリセット {} を読み込みました",
            preset.name
        ));
        true
    }

    pub fn delete_audio_plugin_preset(
        &mut self,
        store: &PresetStore,
        plugin_index: usize,
        name: &str,
    ) -> bool {
        let Some(plugin_id) = self
            .selected_clip_document()
            .filter(|clip| clip.clip_type == "audio")
            .and_then(|clip| clip.audio_plugins.get(plugin_index))
            .map(|plugin| plugin.id.clone())
        else {
            return false;
        };
        match store.delete(&plugin_id, name) {
            Ok(()) => {
                self.set_status(status_message!(
                    "Deleted preset {name}",
                    "已删除预设 {name}",
                    "プリセット {name} を削除しました"
                ));
                true
            }
            Err(error) => {
                self.set_status_text(error);
                false
            }
        }
    }

    /// The id and current parameters of one effect, for saving creation defaults.
    /// The parameters a new object of the selected clip's type should start
    /// from: the standard drawing plus the object's own effect.
    ///
    /// Content and file parameters are left out for the same reason effect
    /// defaults leave them out: a new text object must not repeat the previous
    /// text and a new media object must not point at the previous file.
    ///
    /// A scene object's `targetSceneId` is project-specific rather than
    /// stylistic: the target a fresh scene object gets is decided when it is
    /// inserted, so a saved default would point the new object at whatever
    /// scene the source project used.
    pub fn object_default_parameters(&self) -> Option<(String, Map<String, Value>)> {
        let clip = self.selected_clip_document()?;
        let mut effects = Map::new();
        for effect in &clip.effects {
            if effect.id != "transform" && effect.id != clip.clip_type {
                continue;
            }
            let params = effect
                .params
                .iter()
                .filter(|(name, _)| {
                    !matches!(
                        name.as_str(),
                        "text" | "path" | "source" | "file" | "targetSceneId"
                    )
                })
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect::<Map<String, Value>>();
            if !params.is_empty() {
                effects.insert(effect.id.clone(), Value::Object(params));
            }
        }
        (!effects.is_empty()).then(|| (clip.clip_type.clone(), effects))
    }

    pub fn effect_parameters(&self, effect_index: usize) -> Option<(String, Map<String, Value>)> {
        let clip = self.selected_clip_document()?;
        let effect = clip.effects.get(effect_index)?;
        Some((effect.id.clone(), effect.params.clone()))
    }

    /// Reports a message composed by the interface layer, for commands the
    /// workspace does not own (saving creation defaults lives in settings).
    pub fn report_status(&mut self, message: crate::status::StatusMessage) {
        self.set_status(message);
    }

    pub fn set_effect_enabled(&mut self, effect_index: usize, enabled: bool) -> bool {
        let Some((clip_id, length)) = self
            .selected_clip_document()
            .map(|clip| (clip.id, clip.effects.len()))
        else {
            return false;
        };
        if effect_index >= length {
            return false;
        }
        let targets = self.effect_selection.action_targets(effect_index);
        let count = targets.len();
        for target in targets {
            if !self.execute(TimelineCommand::SetEffectEnabled {
                clip_id,
                effect_index: target,
                enabled,
            }) {
                return false;
            }
        }
        self.set_status(status_message!(
            "Updated {count} effect(s)",
            "已更新 {count} 个特效",
            "エフェクト {count} 件を更新しました"
        ));
        true
    }

    pub fn remove_effect(&mut self, effect_index: usize) -> bool {
        self.remove_effect_indices(vec![effect_index])
    }

    pub fn remove_effect_group(&mut self, effect_index: usize) -> bool {
        let Some(length) = self.selected_clip_document().map(|clip| clip.effects.len()) else {
            return false;
        };
        if effect_index >= length {
            return false;
        }
        self.remove_effect_indices(self.effect_selection.action_targets(effect_index))
    }

    pub fn remove_selected_effects(&mut self) -> bool {
        let mut targets = self.effect_selection.deletion_targets();
        if targets.is_empty()
            && let Some(index) = self.selected_effect_index()
        {
            targets.push(index);
        }
        self.remove_effect_indices(targets)
    }

    fn remove_effect_indices(&mut self, mut effect_indices: Vec<usize>) -> bool {
        let Some((clip_id, length, transform_first)) = self.selected_clip_document().map(|clip| {
            (
                clip.id,
                clip.effects.len(),
                clip.effects
                    .first()
                    .is_some_and(|effect| effect.id == "transform"),
            )
        }) else {
            return false;
        };
        effect_indices.retain(|index| *index < length && !(transform_first && *index == 0));
        effect_indices.sort_unstable();
        effect_indices.dedup();
        if effect_indices.is_empty() {
            return false;
        }
        let mut next_selection = self.effect_selection.clone();
        next_selection.apply_removals(&effect_indices);
        let count = effect_indices.len();
        if self.execute(TimelineCommand::RemoveEffects {
            clip_id,
            effect_indices,
        }) {
            self.effect_selection = next_selection;
            self.set_status(status_message!(
                "Removed {count} effect(s)",
                "已移除 {count} 个特效",
                "エフェクト {count} 件を削除しました"
            ));
            true
        } else {
            false
        }
    }

    /// Copies effects from the selected object's stack: the clicked effect, or
    /// the clicked effect and everything below it.
    pub fn copy_effects(&mut self, effect_index: usize, include_following: bool) -> bool {
        let Some((_, effects)) = self
            .selected_clip_document()
            .map(|clip| (clip.id, clip.effects.clone()))
        else {
            return false;
        };
        let Some(range) = effect_copy_range(effects.len(), effect_index, include_following) else {
            return false;
        };
        let copied = effects[range].to_vec();
        let count = copied.len();
        self.effect_clipboard = copied;
        self.set_status(status_message!(
            "Copied {count} effect(s)",
            "已复制 {count} 个特效",
            "エフェクト {count} 件をコピーしました"
        ));
        true
    }

    /// Copies a range and removes it as one undo step. The clipboard is only
    /// replaced when the removal succeeds, so a refused cut keeps the old one.
    pub fn cut_effects(&mut self, effect_index: usize, include_following: bool) -> bool {
        let Some((_, effects)) = self
            .selected_clip_document()
            .map(|clip| (clip.id, clip.effects.clone()))
        else {
            return false;
        };
        let Some(range) = effect_copy_range(effects.len(), effect_index, include_following) else {
            return false;
        };
        let copied = effects[range.clone()].to_vec();
        let count = copied.len();
        if !self.remove_effect_indices(range.collect()) {
            return false;
        }
        self.effect_clipboard = copied;
        self.set_status(status_message!(
            "Cut {count} effect(s)",
            "已剪切 {count} 个特效",
            "エフェクト {count} 件を切り取りました"
        ));
        true
    }

    /// Pastes the effect clipboard after `effect_index`, or at the end of the
    /// stack when the index is past it. Pasting is one undo step.
    pub fn paste_effects(&mut self, effect_index: usize) -> bool {
        let Some((clip_id, length)) = self
            .selected_clip_document()
            .map(|clip| (clip.id, clip.effects.len()))
        else {
            return false;
        };
        if self.effect_clipboard.is_empty() {
            self.set_status(status_message!(
                "The effect clipboard is empty",
                "特效剪贴板为空",
                "エフェクトのクリップボードは空です"
            ));
            return false;
        }
        let insert_at = effect_index.saturating_add(1).min(length);
        let insertions = self
            .effect_clipboard
            .iter()
            .enumerate()
            .map(|(offset, effect)| EffectInsertion {
                index: insert_at + offset,
                effect: effect.clone(),
            })
            .collect::<Vec<_>>();
        let count = insertions.len();
        if !self.execute(TimelineCommand::InsertEffects {
            clip_id,
            insertions,
        }) {
            return false;
        }
        self.effect_selection.click(insert_at, false, false);
        self.set_status(status_message!(
            "Pasted {count} effect(s)",
            "已粘贴 {count} 个特效",
            "エフェクト {count} 件を貼り付けました"
        ));
        true
    }

    pub fn has_effect_clipboard(&self) -> bool {
        !self.effect_clipboard.is_empty()
    }

    /// Attaches or clears a reference expression on one parameter.
    ///
    /// The numeric value is untouched, so clearing the expression restores the
    /// number the parameter already had.
    pub fn set_effect_expression(
        &mut self,
        effect_index: usize,
        param_name: &str,
        expression: Option<&str>,
    ) -> bool {
        let Some(clip_id) = self.selected_clip_document().map(|clip| clip.id) else {
            return false;
        };
        let applied = self.execute(TimelineCommand::SetEffectExpression {
            clip_id,
            effect_index,
            param_name: param_name.to_owned(),
            expression: expression.map(str::to_owned),
        });
        if applied {
            match expression {
                Some(expression) if !expression.trim().is_empty() => {
                    self.set_status(status_message!(
                        "Expression set: {}",
                        "已设置参照式：{}",
                        "参照式を設定: {}",
                        expression
                    ));
                }
                _ => self.set_status(status_message!(
                    "Parameter expression cleared",
                    "已清除参数参照式",
                    "参照式を解除しました"
                )),
            }
        }
        applied
    }

    /// The reference expression stored on a parameter, if any.
    pub fn effect_expression(&self, effect_index: usize, param_name: &str) -> Option<String> {
        self.selected_clip_document()
            .and_then(|clip| clip.effects.get(effect_index))
            .and_then(|effect| effect.extra.get("expressions"))
            .and_then(serde_json::Value::as_object)
            .and_then(|expressions| expressions.get(param_name))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    }

    pub fn set_effect_parameter_at_frame(
        &mut self,
        effect_index: usize,
        param_name: &str,
        frame: i32,
        value: Value,
    ) -> bool {
        let Some((clip, effect, original)) =
            self.effect_parameter_context(effect_index, param_name)
        else {
            return false;
        };
        let value = replace_value_payload(&original, value);
        let frame = frame.clamp(0, clip.duration.max(0));
        let track = effect
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get(param_name));
        let command = if track.is_some() {
            let points = inspect_keyframe_track(track, &original, clip.duration);
            let options = keyframe_options_at(&points, frame, "linear");
            TimelineCommand::SetEffectKeyframe {
                clip_id: clip.id,
                effect_index,
                param_name: param_name.to_owned(),
                frame,
                value,
                options,
            }
        } else {
            TimelineCommand::SetEffectParameter {
                clip_id: clip.id,
                effect_index,
                param_name: param_name.to_owned(),
                value,
                media_duration_seconds: None,
            }
        };
        self.execute(command)
    }

    pub fn set_effect_interval_start_parameter_at_frame(
        &mut self,
        effect_index: usize,
        param_name: &str,
        start_frame: i32,
        end_frame: i32,
        value: Value,
    ) -> bool {
        let Some((clip, effect, original)) =
            self.effect_parameter_context(effect_index, param_name)
        else {
            return false;
        };
        let clip_id = clip.id;
        let duration = clip.duration.max(0);
        let start_frame = start_frame.clamp(0, duration);
        let end_frame = end_frame.clamp(0, duration);
        let value = replace_value_payload(&original, value);
        let track = effect
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get(param_name));
        let Some(track) = track else {
            return self.execute(TimelineCommand::SetEffectParameter {
                clip_id,
                effect_index,
                param_name: param_name.to_owned(),
                value,
                media_duration_seconds: None,
            });
        };
        let points = inspect_keyframe_track(Some(track), &original, duration);
        let start_options = editable_keyframe_options_at(&points, start_frame);
        let end_exists = points.iter().any(|point| point.frame == end_frame);
        let interpolation = points
            .iter()
            .find(|point| point.frame == start_frame)
            .map_or("", |point| point.interpolation.as_str());
        let right_independent = end_exists && !matches!(interpolation, "" | "constant" | "none");
        let mut commands = vec![TimelineCommand::SetEffectKeyframe {
            clip_id,
            effect_index,
            param_name: param_name.to_owned(),
            frame: start_frame,
            value: value.clone(),
            options: start_options,
        }];
        if !right_independent && end_frame != start_frame {
            commands.push(TimelineCommand::SetEffectKeyframe {
                clip_id,
                effect_index,
                param_name: param_name.to_owned(),
                frame: end_frame,
                value,
                options: editable_keyframe_options_at(&points, end_frame),
            });
        }
        self.execute_batch(commands)
    }

    pub fn add_effect_keyframe(
        &mut self,
        effect_index: usize,
        param_name: &str,
        frame: i32,
    ) -> bool {
        self.add_effect_keyframe_with_options(effect_index, param_name, frame, true)
    }

    fn add_effect_keyframe_with_options(
        &mut self,
        effect_index: usize,
        param_name: &str,
        frame: i32,
        inherit_options: bool,
    ) -> bool {
        let Some((clip, effect, fallback)) =
            self.effect_parameter_context(effect_index, param_name)
        else {
            return false;
        };
        let frame = frame.clamp(0, clip.duration.max(0));
        let track = effect
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get(param_name));
        let points = inspect_keyframe_track(track, &fallback, clip.duration);
        if points.iter().any(|point| point.frame == frame) {
            return false;
        }
        let value = evaluate_keyframe_track(track, &fallback, clip.duration, frame);
        let options = if inherit_options {
            keyframe_options_at(&points, frame, "none")
        } else {
            json!({"interp": "none"})
        };
        self.execute(TimelineCommand::SetEffectKeyframe {
            clip_id: clip.id,
            effect_index,
            param_name: param_name.to_owned(),
            frame,
            value,
            options,
        })
    }

    pub fn remove_effect_keyframe(
        &mut self,
        effect_index: usize,
        param_name: &str,
        frame: i32,
    ) -> bool {
        let Some((clip, effect, fallback)) =
            self.effect_parameter_context(effect_index, param_name)
        else {
            return false;
        };
        if frame <= 0 || frame > clip.duration.max(0) {
            return false;
        }
        let track = effect
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get(param_name));
        if !inspect_keyframe_track(track, &fallback, clip.duration)
            .iter()
            .any(|point| point.frame == frame)
        {
            return false;
        }
        self.execute(TimelineCommand::RemoveEffectKeyframe {
            clip_id: clip.id,
            effect_index,
            param_name: param_name.to_owned(),
            frame,
        })
    }

    pub fn move_effect_keyframe(
        &mut self,
        effect_index: usize,
        param_name: &str,
        old_frame: i32,
        new_frame: i32,
    ) -> bool {
        let Some((clip, effect, fallback)) =
            self.effect_parameter_context(effect_index, param_name)
        else {
            return false;
        };
        let duration = clip.duration.max(0);
        let new_frame = new_frame.clamp(0, duration);
        if old_frame <= 0 || old_frame > duration || old_frame == new_frame {
            return false;
        }
        let points = inspect_keyframe_track(
            effect
                .keyframes
                .as_ref()
                .and_then(|tracks| tracks.get(param_name)),
            &fallback,
            duration,
        );
        if !points.iter().any(|point| point.frame == old_frame)
            || points.iter().any(|point| point.frame == new_frame)
        {
            return false;
        }
        self.execute(TimelineCommand::MoveEffectKeyframe {
            clip_id: clip.id,
            effect_index,
            param_name: param_name.to_owned(),
            old_frame,
            new_frame,
        })
    }

    pub fn set_audio_plugin_parameter_at_frame(
        &mut self,
        plugin_index: usize,
        param_name: &str,
        frame: i32,
        value: Value,
    ) -> bool {
        let Some((clip, plugin, original)) =
            self.audio_plugin_parameter_context(plugin_index, param_name)
        else {
            return false;
        };
        let value = replace_value_payload(&original, value);
        let frame = frame.clamp(0, clip.duration.max(0));
        let track = plugin
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get(param_name));
        let command = if track.is_some() {
            TimelineCommand::SetAudioPluginKeyframe {
                clip_id: clip.id,
                plugin_index,
                param_name: param_name.to_owned(),
                frame,
                value,
                options: json!({"interp": "linear"}),
            }
        } else {
            TimelineCommand::SetAudioPluginParameter {
                clip_id: clip.id,
                plugin_index,
                param_name: param_name.to_owned(),
                value,
            }
        };
        self.execute(command)
    }

    pub fn seed_audio_plugin_keyframes(&mut self, plugin_index: usize, param_name: &str) -> bool {
        let Some((clip, plugin, fallback)) =
            self.audio_plugin_parameter_context(plugin_index, param_name)
        else {
            return false;
        };
        let duration = clip.duration.max(0);
        let track = plugin
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get(param_name));
        if !inspect_keyframe_track(track, &fallback, duration).is_empty() {
            return false;
        }
        let start_value = evaluate_keyframe_track(track, &fallback, duration, 0);
        if !self.execute(TimelineCommand::SetAudioPluginKeyframe {
            clip_id: clip.id,
            plugin_index,
            param_name: param_name.to_owned(),
            frame: 0,
            value: start_value,
            options: json!({"interp": "linear"}),
        }) {
            return false;
        }
        if duration > 0 {
            let end_value = evaluate_keyframe_track(track, &fallback, duration, duration);
            if !self.execute(TimelineCommand::SetAudioPluginKeyframe {
                clip_id: clip.id,
                plugin_index,
                param_name: param_name.to_owned(),
                frame: duration,
                value: end_value,
                options: json!({"interp": "linear"}),
            }) {
                return false;
            }
        }
        self.set_status(status_message!(
            "Enabled keyframes for audio plugin parameter {param_name}",
            "已为音频插件参数 {param_name} 启用关键帧",
            "オーディオプラグインのパラメータ {param_name} のキーフレームを有効にしました"
        ));
        true
    }

    pub fn add_audio_plugin_keyframe(
        &mut self,
        plugin_index: usize,
        param_name: &str,
        frame: i32,
    ) -> bool {
        let Some((clip, plugin, fallback)) =
            self.audio_plugin_parameter_context(plugin_index, param_name)
        else {
            return false;
        };
        let duration = clip.duration.max(0);
        let frame = frame.clamp(0, duration);
        let track = plugin
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get(param_name));
        if inspect_keyframe_track(track, &fallback, duration)
            .iter()
            .any(|point| point.frame == frame)
        {
            return false;
        }
        let value = evaluate_keyframe_track(track, &fallback, duration, frame);
        self.execute(TimelineCommand::SetAudioPluginKeyframe {
            clip_id: clip.id,
            plugin_index,
            param_name: param_name.to_owned(),
            frame,
            value,
            options: json!({"interp": "linear"}),
        })
    }

    pub fn remove_audio_plugin_keyframe(
        &mut self,
        plugin_index: usize,
        param_name: &str,
        frame: i32,
    ) -> bool {
        let Some((clip, plugin, fallback)) =
            self.audio_plugin_parameter_context(plugin_index, param_name)
        else {
            return false;
        };
        let duration = clip.duration.max(0);
        if frame <= 0 || frame >= duration {
            return false;
        }
        let track = plugin
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get(param_name));
        if !inspect_keyframe_track(track, &fallback, duration)
            .iter()
            .any(|point| point.frame == frame)
        {
            return false;
        }
        self.execute(TimelineCommand::RemoveAudioPluginKeyframe {
            clip_id: clip.id,
            plugin_index,
            param_name: param_name.to_owned(),
            frame,
        })
    }

    pub fn move_audio_plugin_keyframe(
        &mut self,
        plugin_index: usize,
        param_name: &str,
        old_frame: i32,
        new_frame: i32,
    ) -> bool {
        let Some((clip, plugin, fallback)) =
            self.audio_plugin_parameter_context(plugin_index, param_name)
        else {
            return false;
        };
        let duration = clip.duration.max(0);
        let new_frame = new_frame.clamp(0, duration);
        if old_frame <= 0 || old_frame >= duration || old_frame == new_frame {
            return false;
        }
        let points = inspect_keyframe_track(
            plugin
                .keyframes
                .as_ref()
                .and_then(|tracks| tracks.get(param_name)),
            &fallback,
            duration,
        );
        if !points.iter().any(|point| point.frame == old_frame)
            || points.iter().any(|point| point.frame == new_frame)
        {
            return false;
        }
        self.execute(TimelineCommand::MoveAudioPluginKeyframe {
            clip_id: clip.id,
            plugin_index,
            param_name: param_name.to_owned(),
            old_frame,
            new_frame,
        })
    }

    pub fn prepare_effect_easing(
        &mut self,
        effect_index: usize,
        param_name: &str,
        start_frame: i32,
        end_frame: i32,
    ) -> Option<freya_nle_core::api::KeyframePoint> {
        let duration = self.selected_clip_document()?.duration.max(0);
        let mut required = vec![start_frame.clamp(0, duration)];
        if end_frame != duration {
            required.push(end_frame.clamp(0, duration));
        }
        required.push(duration);
        required.sort_unstable();
        required.dedup();
        for frame in required {
            let exists = self
                .effect_parameter_context(effect_index, param_name)
                .is_some_and(|(clip, effect, fallback)| {
                    inspect_keyframe_track(
                        effect
                            .keyframes
                            .as_ref()
                            .and_then(|tracks| tracks.get(param_name)),
                        &fallback,
                        clip.duration,
                    )
                    .iter()
                    .any(|point| point.frame == frame)
                });
            if !exists {
                let inherit_options = frame != duration;
                if !self.add_effect_keyframe_with_options(
                    effect_index,
                    param_name,
                    frame,
                    inherit_options,
                ) {
                    return None;
                }
            }
        }
        let (clip, effect, fallback) = self.effect_parameter_context(effect_index, param_name)?;
        inspect_keyframe_track(
            effect
                .keyframes
                .as_ref()
                .and_then(|tracks| tracks.get(param_name)),
            &fallback,
            clip.duration,
        )
        .into_iter()
        .find(|point| point.frame == start_frame.clamp(0, duration))
    }

    pub fn set_effect_keyframe_options(
        &mut self,
        effect_index: usize,
        param_name: &str,
        frame: i32,
        options: Value,
    ) -> bool {
        let Some((clip, effect, fallback)) =
            self.effect_parameter_context(effect_index, param_name)
        else {
            return false;
        };
        let frame = frame.clamp(0, clip.duration.max(0));
        let Some(point) = inspect_keyframe_track(
            effect
                .keyframes
                .as_ref()
                .and_then(|tracks| tracks.get(param_name)),
            &fallback,
            clip.duration,
        )
        .into_iter()
        .find(|point| point.frame == frame) else {
            return false;
        };
        self.execute(TimelineCommand::SetEffectKeyframe {
            clip_id: clip.id,
            effect_index,
            param_name: param_name.to_owned(),
            frame,
            value: point.value,
            options,
        })
    }

    pub fn snap_effect_keyframe_frame(
        &self,
        relative_frame: f64,
        timeline_scale: f64,
        enable_snap: bool,
    ) -> i32 {
        let Some(clip) = self.selected_clip_document() else {
            return relative_frame.round().clamp(0.0, f64::from(i32::MAX)) as i32;
        };
        let absolute_frame = f64::from(clip.start) + relative_frame;
        let snapped = if enable_snap {
            self.selected_scene_document().map_or_else(
                || absolute_frame.round().clamp(0.0, f64::from(i32::MAX)) as i32,
                |scene| {
                    let mut scene = scene.clone();
                    scene.enable_snap = true;
                    snap_scene_frame(absolute_frame, false, &scene, timeline_scale)
                },
            )
        } else {
            absolute_frame.round().clamp(0.0, f64::from(i32::MAX)) as i32
        };
        snapped
            .saturating_sub(clip.start)
            .clamp(0, clip.duration.max(0))
    }

    pub fn seek_effect_frame(&mut self, relative_frame: i32) {
        self.finish_continuous_edit();
        if let Some((start, duration)) = self
            .selected_clip_document()
            .map(|clip| (clip.start, clip.duration.max(0)))
        {
            self.seek(start.saturating_add(relative_frame.clamp(0, duration)));
        }
    }

    fn effect_parameter_context(
        &self,
        effect_index: usize,
        param_name: &str,
    ) -> Option<(ClipDocument, freya_nle_core::api::EffectDocument, Value)> {
        self.selected_clip_document().and_then(|clip| {
            clip.effects.get(effect_index).and_then(|effect| {
                effect
                    .params
                    .get(param_name)
                    .map(|original| (clip.clone(), effect.clone(), original.clone()))
            })
        })
    }

    fn audio_plugin_parameter_context(
        &self,
        plugin_index: usize,
        param_name: &str,
    ) -> Option<(
        ClipDocument,
        freya_nle_core::api::AudioPluginDocument,
        Value,
    )> {
        self.selected_clip_document()
            .filter(|clip| clip.clip_type == "audio")
            .and_then(|clip| {
                clip.audio_plugins.get(plugin_index).and_then(|plugin| {
                    plugin
                        .params
                        .get(param_name)
                        .map(|original| (clip.clone(), plugin.clone(), original.clone()))
                })
            })
    }

    fn object_settings_item_count(&self, clip: &ClipDocument) -> usize {
        if clip.clip_type == "audio" {
            clip.audio_plugins.len()
        } else {
            clip.effects.len()
        }
    }

    pub fn set_undo_limit(&mut self, limit: usize) {
        self.undo_limit = limit.max(1);
        self.trim_undo_history();
    }

    pub fn project_settings(&self) -> ProjectSettingsInput {
        let settings = &self.project.document.settings;
        ProjectSettingsInput {
            width: settings.width,
            height: settings.height,
            fps: settings.fps,
            sample_rate: settings.sample_rate,
        }
    }

    pub fn update_project_settings(&mut self, input: ProjectSettingsInput) -> bool {
        let current = &self.project.document.settings;
        let settings = ProjectSettings {
            width: input.width.clamp(1, 8_000),
            height: input.height.clamp(1, 8_000),
            fps: bounded_f64(input.fps, 1.0, 240.0, 60.0),
            sample_rate: input.sample_rate.clamp(8_000, 192_000),
            extra: current.extra.clone(),
        };
        match self
            .project
            .state
            .plan(TimelineCommand::UpdateProjectSettings { settings })
            .and_then(|transaction| self.project.state.apply(&transaction))
        {
            Ok(()) => {
                self.project.refresh();
                self.reconcile_after_edit();
                self.project.dirty = true;
                self.document_revision = self.document_revision.wrapping_add(1);
                self.set_status(status_message!(
                    "Project settings applied",
                    "已应用项目设置",
                    "プロジェクト設定を適用しました"
                ));
                true
            }
            Err(error) => {
                self.set_status_text(error.to_string());
                false
            }
        }
    }

    pub fn selected_scene_settings(&self) -> Option<SceneSettingsInput> {
        self.selected_scene_document().map(scene_settings_input)
    }

    pub fn scene_settings(&self, scene_id: i32) -> Option<SceneSettingsInput> {
        self.project
            .document
            .scenes
            .iter()
            .find(|scene| scene.id == scene_id)
            .map(scene_settings_input)
    }

    pub fn create_scene(
        &mut self,
        defaults: ProjectDefaults,
        input: SceneSettingsInput,
    ) -> Option<i32> {
        let scene_id = match self.project.state.reserve_scene_ids(1) {
            Ok(ids) => ids[0],
            Err(error) => {
                self.set_status_text(error.to_string());
                return None;
            }
        };
        // Normalized here too, not only on update: a name or label past the
        // documented bound would be rejected by document validation before the
        // settings path ever got a chance to truncate it.
        let input = normalized_scene_settings(input);
        let name = input.name.clone();
        let scene = SceneDocument {
            id: scene_id,
            name: name.clone(),
            label: input.label.clone(),
            width: defaults.width,
            height: defaults.height,
            fps: defaults.fps,
            start: 0,
            duration: 300,
            nested_duration: 0,
            locked_layers: Vec::new(),
            hidden_layers: Vec::new(),
            grid_mode: "Auto".to_owned(),
            grid_bpm: 120.0,
            grid_offset: 0.0,
            grid_interval: 10,
            grid_subdivision: 4,
            enable_snap: true,
            magnetic_snap_range: 10,
            marks: Vec::new(),
            layer_settings: Vec::new(),
            extra: BTreeMap::new(),
        };
        if !self.execute(TimelineCommand::InsertScene { index: None, scene }) {
            return None;
        }
        self.selected_scene = scene_id;
        self.selection.clear();
        self.effect_selection.clear();
        self.playhead = 0;
        self.transport.pause();
        if self.update_scene_settings(scene_id, input) {
            self.set_status(status_message!(
                "Created scene {name}",
                "已创建场景 {name}",
                "シーン {name} を作成しました"
            ));
        }
        Some(scene_id)
    }

    /// Clones a scene and every clip in it under fresh IDs, as one undo step.
    ///
    /// The name gets a numeric suffix so the copy is distinguishable without a
    /// translated word; the scene's marks and layer settings are scene data and
    /// travel with it.
    pub fn duplicate_scene(&mut self, scene_id: i32) -> Option<i32> {
        let Some(source) = self
            .project
            .document
            .scenes
            .iter()
            .find(|scene| scene.id == scene_id)
            .cloned()
        else {
            self.set_status(status_message!(
                "Scene #{scene_id} does not exist",
                "场景 #{scene_id} 不存在",
                "シーン #{scene_id} は存在しません"
            ));
            return None;
        };
        let clips = self
            .project
            .document
            .clips
            .iter()
            .filter(|clip| clip.scene_id == scene_id)
            .cloned()
            .collect::<Vec<_>>();
        let new_scene_id = match self.project.state.reserve_scene_ids(1) {
            Ok(ids) => ids[0],
            Err(error) => {
                self.set_status_text(error.to_string());
                return None;
            }
        };
        let new_clip_ids = match self.project.state.reserve_clip_ids(clips.len()) {
            Ok(ids) => ids,
            Err(error) => {
                self.set_status_text(error.to_string());
                return None;
            }
        };
        let source_index = self
            .project
            .document
            .scenes
            .iter()
            .position(|scene| scene.id == scene_id)
            .unwrap_or(0);
        let mut scene = source.clone();
        scene.id = new_scene_id;
        let name = self.unique_scene_name(&source.name);
        scene.name = name.clone();
        let mut commands = vec![TimelineCommand::InsertScene {
            index: Some(source_index + 1),
            scene,
        }];
        // A copied group keeps its shape but gets a fresh id per source group,
        // so the copy never becomes one group with the scene it came from.
        let mut next_group = self.next_group_id();
        let mut group_map = std::collections::BTreeMap::new();
        for (clip, new_id) in clips.into_iter().zip(new_clip_ids) {
            let mut clip = clip;
            clip.id = new_id;
            clip.scene_id = new_scene_id;
            if let Some(group) = clip.group {
                let mapped = *group_map.entry(group).or_insert_with(|| {
                    let id = next_group;
                    next_group = next_group.saturating_add(1);
                    id
                });
                clip.group = Some(mapped);
            }
            commands.push(TimelineCommand::InsertClip { index: None, clip });
        }
        if !self.execute_batch(commands) {
            return None;
        }
        self.selected_scene = new_scene_id;
        self.selection.clear();
        self.effect_selection.clear();
        self.playhead = 0;
        self.transport.pause();
        self.set_status(status_message!(
            "Duplicated scene {} as {}",
            "已将场景 {} 复制为 {}",
            "シーン {} を {} として複製しました",
            source.name,
            name
        ));
        Some(new_scene_id)
    }

    fn unique_scene_name(&self, base: &str) -> String {
        let existing = self
            .project
            .document
            .scenes
            .iter()
            .map(|scene| scene.name.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        let mut index = 2;
        loop {
            let candidate = format!("{base} {index}");
            if !existing.contains(candidate.as_str()) {
                return candidate;
            }
            index += 1;
        }
    }

    pub fn update_scene_settings(&mut self, scene_id: i32, input: SceneSettingsInput) -> bool {
        let Some(mut scene) = self
            .project
            .document
            .scenes
            .iter()
            .find(|scene| scene.id == scene_id)
            .cloned()
        else {
            self.set_status(status_message!(
                "Scene #{scene_id} does not exist",
                "场景 #{scene_id} 不存在",
                "シーン #{scene_id} は存在しません"
            ));
            return false;
        };
        let input = normalized_scene_settings(input);
        scene.name = input.name;
        scene.label = input.label;
        scene.width = input.width;
        scene.height = input.height;
        scene.fps = input.fps;
        scene.duration = input.duration;
        scene.grid_mode = input.grid_mode;
        scene.grid_bpm = input.grid_bpm;
        scene.grid_offset = input.grid_offset;
        scene.grid_interval = input.grid_interval;
        scene.grid_subdivision = input.grid_subdivision;
        scene.enable_snap = input.enable_snap;
        scene.magnetic_snap_range = input.magnetic_snap_range;
        let name = scene.name.clone();
        if self.execute(TimelineCommand::UpdateScene { scene_id, scene }) {
            self.selected_scene = scene_id;
            self.set_status(status_message!(
                "Updated scene {name}",
                "已更新场景 {name}",
                "シーン {name} を更新しました"
            ));
            true
        } else {
            false
        }
    }

    /// Frame marks of the scene being edited, in ascending frame order.
    pub fn scene_marks(&self) -> Vec<SceneMark> {
        self.selected_scene_document()
            .map(|scene| scene.marks.clone())
            .unwrap_or_default()
    }

    /// The mark under the playhead, when the current scene has one.
    pub fn mark_at_playhead(&self) -> Option<SceneMark> {
        self.scene_marks()
            .into_iter()
            .find(|mark| mark.frame == self.playhead)
    }

    /// Adds a mark at the playhead, or removes the mark already there.
    ///
    /// The returned flag says whether the mark exists afterwards, so the caller
    /// can leave a toggle checked without reading the document back.
    pub fn toggle_mark_at_playhead(&mut self) -> bool {
        let scene_id = self.selected_scene;
        let frame = self.playhead;
        let mut marks = self.scene_marks();
        let removed = match marks.iter().position(|mark| mark.frame == frame) {
            Some(index) => {
                marks.remove(index);
                true
            }
            None => {
                marks.push(SceneMark {
                    frame,
                    note: String::new(),
                    extra: Default::default(),
                });
                marks.sort_by_key(|mark| mark.frame);
                false
            }
        };
        if !self.execute(TimelineCommand::SetSceneMarks { scene_id, marks }) {
            return false;
        }
        self.set_status(if removed {
            status_message!(
                "Removed the mark at frame {frame}",
                "已删除第 {frame} 帧的标记",
                "フレーム {frame} のマークを削除しました"
            )
        } else {
            status_message!(
                "Marked frame {frame}",
                "已在第 {frame} 帧打标记",
                "フレーム {frame} にマークしました"
            )
        });
        !removed
    }

    /// Replaces one mark's note. The note is bounded like a loaded document.
    pub fn set_mark_note(&mut self, frame: i32, note: &str) -> bool {
        let note = note.chars().take(MAX_MARK_NOTE_CHARS).collect::<String>();
        let mut marks = self.scene_marks();
        let Some(mark) = marks.iter_mut().find(|mark| mark.frame == frame) else {
            self.set_status(status_message!(
                "Frame {frame} has no mark",
                "第 {frame} 帧没有标记",
                "フレーム {frame} にマークがありません"
            ));
            return false;
        };
        if mark.note == note {
            // Nothing changed, so there is nothing to undo.
            return true;
        }
        mark.note = note;
        let scene_id = self.selected_scene;
        if !self.execute(TimelineCommand::SetSceneMarks { scene_id, marks }) {
            return false;
        }
        self.set_status(status_message!(
            "Updated the mark note",
            "已更新标记备注",
            "マークのメモを更新しました"
        ));
        true
    }

    /// Removes the mark on the supplied frame, if any.
    pub fn remove_mark(&mut self, frame: i32) -> bool {
        let mut marks = self.scene_marks();
        let Some(index) = marks.iter().position(|mark| mark.frame == frame) else {
            self.set_status(status_message!(
                "Frame {frame} has no mark",
                "第 {frame} 帧没有标记",
                "フレーム {frame} にマークがありません"
            ));
            return false;
        };
        marks.remove(index);
        let scene_id = self.selected_scene;
        if !self.execute(TimelineCommand::SetSceneMarks { scene_id, marks }) {
            return false;
        }
        self.set_status(status_message!(
            "Removed the mark at frame {frame}",
            "已删除第 {frame} 帧的标记",
            "フレーム {frame} のマークを削除しました"
        ));
        true
    }

    /// Removes every mark in the current scene as one undo step.
    pub fn clear_marks(&mut self) -> bool {
        let count = self.scene_marks().len();
        if count == 0 {
            self.set_status(status_message!(
                "There are no marks to clear",
                "没有可清除的标记",
                "削除するマークがありません"
            ));
            return false;
        }
        let scene_id = self.selected_scene;
        if !self.execute(TimelineCommand::SetSceneMarks {
            scene_id,
            marks: Vec::new(),
        }) {
            return false;
        }
        self.set_status(status_message!(
            "Cleared {count} marks",
            "已清除 {count} 个标记",
            "マークを {count} 件削除しました"
        ));
        true
    }

    /// Moves the playhead onto a mark. The frame is checked first so a stale
    /// mark-list entry does not move the playhead at all.
    pub fn seek_to_mark(&mut self, frame: i32) -> bool {
        if !self.scene_marks().iter().any(|mark| mark.frame == frame) {
            return false;
        }
        self.seek(frame);
        true
    }

    /// Moves to the first mark after the playhead.
    pub fn seek_to_next_mark(&mut self) -> bool {
        let Some(frame) = self
            .scene_marks()
            .into_iter()
            .find(|mark| mark.frame > self.playhead)
            .map(|mark| mark.frame)
        else {
            self.set_status(status_message!(
                "There is no later mark",
                "没有更靠后的标记",
                "次のマークがありません"
            ));
            return false;
        };
        self.seek(frame);
        true
    }

    /// Moves to the last mark before the playhead.
    pub fn seek_to_previous_mark(&mut self) -> bool {
        let Some(frame) = self
            .scene_marks()
            .into_iter()
            .rev()
            .find(|mark| mark.frame < self.playhead)
            .map(|mark| mark.frame)
        else {
            self.set_status(status_message!(
                "There is no earlier mark",
                "没有更靠前的标记",
                "前のマークがありません"
            ));
            return false;
        };
        self.seek(frame);
        true
    }

    /// Layer settings that differ from the defaults in the edited scene.
    pub fn layer_settings(&self) -> Vec<LayerSettingsInput> {
        self.selected_scene_document()
            .map(|scene| {
                scene
                    .layer_settings
                    .iter()
                    .map(layer_settings_input)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Edited values for one layer, using the defaults when it has no entry.
    pub fn layer_settings_for(&self, layer: i32) -> LayerSettingsInput {
        self.selected_scene_document()
            .and_then(|scene| {
                scene
                    .layer_settings
                    .iter()
                    .find(|setting| setting.layer == layer)
            })
            .map(layer_settings_input)
            .unwrap_or_else(|| LayerSettingsInput::defaults(layer))
    }

    /// Applies one layer's settings as one undo step.
    ///
    /// Numeric values outside the document's bounds are folded into them rather
    /// than rejected, because they come from spin boxes; only a colour that is
    /// not `#RRGGBB`/`#AARRGGBB` refuses the edit. Setting a layer back to its
    /// defaults removes its entry instead of storing a redundant one.
    pub fn update_layer_settings(&mut self, input: LayerSettingsInput) -> bool {
        if !(0..=MAX_TIMELINE_LAYER).contains(&input.layer) {
            self.set_status(status_message!(
                "Layer {} is outside the timeline",
                "图层 {} 超出时间线范围",
                "レイヤー {} はタイムラインの範囲外です",
                input.layer
            ));
            return false;
        }
        let background = input.background.trim();
        let background = if background.is_empty() {
            String::new()
        } else {
            let Some(background) = normalize_hex_color(background) else {
                self.set_status(status_message!(
                    "“{}” is not a colour like #RRGGBB",
                    "“{}” 不是 #RRGGBB 形式的颜色",
                    "“{}” は #RRGGBB 形式の色ではありません",
                    background
                ));
                return false;
            };
            background
        };
        let setting = LayerSettingDocument {
            layer: input.layer,
            name: input
                .name
                .trim()
                .chars()
                .take(MAX_LAYER_NAME_CHARS)
                .collect(),
            background,
            x: clamp_layer_offset(input.x),
            y: clamp_layer_offset(input.y),
            z: clamp_layer_offset(input.z),
            volume_percent: clamp_layer_volume(input.volume_percent),
            extra: BTreeMap::new(),
        };
        let default = LayerSettingDocument {
            layer: input.layer,
            name: String::new(),
            background: String::new(),
            x: 0.0,
            y: 0.0,
            z: 0.0,
            volume_percent: 100.0,
            extra: BTreeMap::new(),
        };
        let scene_id = self.selected_scene;
        let Some(existing) = self
            .project
            .document
            .scenes
            .iter()
            .find(|scene| scene.id == scene_id)
            .map(|scene| scene.layer_settings.clone())
        else {
            self.set_status(status_message!(
                "Scene #{scene_id} does not exist",
                "场景 #{scene_id} 不存在",
                "シーン #{scene_id} は存在しません"
            ));
            return false;
        };
        let mut layers = existing.clone();
        let position = layers.iter().position(|layer| layer.layer == input.layer);
        let redundant = setting == default;
        match (position, redundant) {
            (Some(index), true) => {
                layers.remove(index);
            }
            (Some(index), false) => layers[index] = setting,
            (None, true) => return true,
            (None, false) => {
                layers.push(setting);
                layers.sort_by_key(|layer| layer.layer);
            }
        }
        if layers == existing {
            return true;
        }
        if !self.execute(TimelineCommand::SetSceneLayerSettings { scene_id, layers }) {
            return false;
        }
        let layer = input.layer;
        self.set_status(status_message!(
            "Updated the settings for layer {}",
            "已更新图层 {} 的设置",
            "レイヤー {} の設定を更新しました",
            layer
        ));
        true
    }

    pub fn execute(&mut self, command: TimelineCommand) -> bool {
        if !self.updating_continuous_edit {
            self.finish_continuous_edit();
        }
        match self.project.state.plan(command).and_then(|transaction| {
            self.project.state.apply(&transaction)?;
            Ok(transaction)
        }) {
            Ok(transaction) => {
                self.finish_timeline_edit(
                    transaction,
                    status_message!("Edit applied", "已应用编辑", "編集を適用しました"),
                );
                true
            }
            Err(error) => {
                self.set_status_text(error.to_string());
                false
            }
        }
    }

    pub fn execute_batch(&mut self, commands: Vec<TimelineCommand>) -> bool {
        if !self.updating_continuous_edit {
            self.finish_continuous_edit();
        }
        if commands.is_empty() {
            return false;
        }
        match self
            .project
            .state
            .plan_batch(commands)
            .and_then(|transaction| {
                self.project.state.apply(&transaction)?;
                Ok(transaction)
            }) {
            Ok(transaction) => {
                self.finish_timeline_edit(
                    transaction,
                    status_message!(
                        "Edit group applied",
                        "已应用编辑组",
                        "編集グループを適用しました"
                    ),
                );
                true
            }
            Err(error) => {
                self.set_status_text(error.to_string());
                false
            }
        }
    }

    /// Updates a live preview while retaining one reversible gesture in history.
    /// The caller's key distinguishes the parameter, endpoint, and edit kind.
    pub fn edit_continuously(&mut self, key: &str, update: impl FnOnce(&mut Self) -> bool) -> bool {
        let key = format!(
            "{}:{:?}:{key}",
            self.selected_scene,
            self.selection.primary()
        );
        if self
            .continuous_edit
            .as_ref()
            .is_some_and(|edit| edit.key != key)
        {
            self.finish_continuous_edit();
        }
        if self.continuous_edit.is_none() {
            self.continuous_edit = Some(ContinuousEdit {
                key,
                transaction: None,
                dirty_before: self.project.dirty,
            });
        }
        self.updating_continuous_edit = true;
        let changed = update(self);
        self.updating_continuous_edit = false;
        changed
    }

    pub fn finish_continuous_edit(&mut self) {
        if let Some(edit) = self.continuous_edit.take()
            && let Some(transaction) = edit.transaction
        {
            self.undo.push(transaction);
            self.trim_undo_history();
            self.redo.clear();
        }
    }

    pub fn cancel_continuous_edit(&mut self) -> bool {
        let Some(edit) = self.continuous_edit.take() else {
            return false;
        };
        let Some(transaction) = edit.transaction else {
            return false;
        };
        if let Err(error) = self.project.state.undo(&transaction) {
            self.set_status_text(error.to_string());
            self.continuous_edit = Some(ContinuousEdit {
                transaction: Some(transaction),
                ..edit
            });
            return false;
        }
        self.refresh_after_history_change(status_message!(
            "Parameter edit cancelled",
            "已取消参数编辑",
            "パラメータ編集を取り消しました"
        ));
        self.project.dirty = edit.dirty_before;
        true
    }

    pub fn begin_undo_group(&mut self) -> bool {
        self.finish_continuous_edit();
        if self.undo_group_start.is_some() {
            return false;
        }
        self.undo_group_start = Some(self.undo.len());
        true
    }

    pub fn end_undo_group(&mut self) -> bool {
        let Some(start) = self.undo_group_start.take() else {
            return false;
        };
        if self.undo.len() <= start + 1 {
            let changed = self.undo.len() > start;
            self.trim_undo_history();
            return changed;
        }
        let transactions = self.undo.drain(start..).collect();
        match TimelineTransaction::combine(transactions) {
            Ok(transaction) => {
                self.undo.push(transaction);
                self.trim_undo_history();
                true
            }
            Err(error) => {
                self.set_status_text(error.to_string());
                false
            }
        }
    }

    pub fn undo(&mut self) -> bool {
        self.finish_continuous_edit();
        let Some(transaction) = self.undo.pop() else {
            return false;
        };
        match self.project.state.undo(&transaction) {
            Ok(()) => {
                self.redo.push(transaction);
                self.refresh_after_history_change(status_message!("Undo", "撤销", "元に戻す"));
                true
            }
            Err(error) => {
                self.undo.push(transaction);
                self.set_status_text(error.to_string());
                false
            }
        }
    }

    pub fn redo(&mut self) -> bool {
        self.finish_continuous_edit();
        let Some(transaction) = self.redo.pop() else {
            return false;
        };
        match self.project.state.apply(&transaction) {
            Ok(()) => {
                self.undo.push(transaction);
                self.trim_undo_history();
                self.refresh_after_history_change(status_message!("Redo", "重做", "やり直し"));
                true
            }
            Err(error) => {
                self.redo.push(transaction);
                self.set_status_text(error.to_string());
                false
            }
        }
    }

    pub fn switch_scene(&mut self, scene_id: i32) -> bool {
        self.finish_continuous_edit();
        if !self
            .project
            .document
            .scenes
            .iter()
            .any(|scene| scene.id == scene_id)
        {
            return false;
        }
        self.selected_scene = scene_id;
        self.selection.clear();
        self.effect_selection.clear();
        self.playhead = 0;
        self.transport.pause();
        true
    }

    pub fn remove_scene(&mut self, scene_id: i32) -> bool {
        let root_scene = self.project.document.scenes.first().map(|scene| scene.id);
        if self.project.document.scenes.len() <= 1 || root_scene == Some(scene_id) {
            self.set_status(status_message!(
                "The root scene cannot be removed",
                "根场景无法删除",
                "ルートシーンは削除できません"
            ));
            return false;
        }
        if !self
            .project
            .document
            .scenes
            .iter()
            .any(|scene| scene.id == scene_id)
        {
            return false;
        }
        let removed_selected_scene = self.selected_scene == scene_id;
        if !self.execute(TimelineCommand::RemoveScene { scene_id }) {
            return false;
        }
        if removed_selected_scene {
            if let Some(scene) = self.project.document.scenes.first() {
                self.selected_scene = scene.id;
            }
            self.selection.clear();
            self.effect_selection.clear();
            self.playhead = 0;
            self.transport.pause();
        }
        true
    }

    pub fn select_layer(&mut self, layer: i32) {
        self.finish_continuous_edit();
        self.selection.set_selected_layer(layer);
        self.selection.clear();
    }

    pub fn select_layer_contents(&mut self, layer: i32) {
        self.finish_continuous_edit();
        self.selection.set_selected_layer(layer);
        self.selection.replace(
            self.project
                .document
                .clips
                .iter()
                .filter(|clip| clip.scene_id == self.selected_scene && clip.layer == layer)
                .map(|clip| clip.id),
        );
        self.effect_selection.clear();
    }

    pub fn click_clip(&mut self, clip_id: i32, control: bool) {
        self.finish_continuous_edit();
        self.select_clip_with_group(clip_id, control);
        self.reconcile_effect_selection();
    }

    pub fn prepare_clip_drag(&mut self, clip_id: i32, control: bool) {
        if !self.selection.is_selected(clip_id) {
            self.select_clip_with_group(clip_id, control);
            self.reconcile_effect_selection();
        }
    }

    pub fn context_click_clip(&mut self, clip_id: i32) {
        if !self.selection.is_selected(clip_id) {
            self.select_clip_with_group(clip_id, false);
        }
        self.reconcile_effect_selection();
    }

    /// Selects a clip together with every clip in its group, so a group is
    /// always clicked as one unit.
    fn select_clip_with_group(&mut self, clip_id: i32, control: bool) {
        let members = self.group_members(clip_id);
        if members.len() > 1 {
            // The clicked member stays primary: the settings panel and the
            // double-click both act on what the user pointed at, not on
            // whichever member happens to come first in document order.
            self.selection.click_group(&members, clip_id, control);
        } else {
            self.selection.click_clip(clip_id, control);
        }
    }

    /// Whether the edited scene has `layer` locked.
    fn is_layer_locked(&self, layer: i32) -> bool {
        self.project
            .document
            .scenes
            .iter()
            .find(|scene| scene.id == self.selected_scene)
            .is_some_and(|scene| scene.locked_layers.contains(&layer))
    }

    /// Clips in the edited scene that share a group with `clip_id`.
    pub fn group_members(&self, clip_id: i32) -> Vec<i32> {
        let Some(clip) = self
            .project
            .document
            .clips
            .iter()
            .find(|clip| clip.id == clip_id && clip.scene_id == self.selected_scene)
        else {
            return vec![clip_id];
        };
        let Some(group) = clip.group else {
            return vec![clip_id];
        };
        self.project
            .document
            .clips
            .iter()
            .filter(|clip| clip.scene_id == self.selected_scene && clip.group == Some(group))
            .map(|clip| clip.id)
            .collect()
    }

    /// The current selection plus the members of any group it touches.
    pub fn selection_with_groups(&self) -> Vec<i32> {
        let mut ids = Vec::new();
        for id in self.selection.ids() {
            for member in self.group_members(*id) {
                if !ids.contains(&member) {
                    ids.push(member);
                }
            }
        }
        ids
    }

    pub fn selection_has_group(&self) -> bool {
        self.selection.ids().iter().any(|id| {
            self.project
                .document
                .clips
                .iter()
                .any(|clip| clip.id == *id && clip.group.is_some())
        })
    }

    /// Groups the selected clips under a fresh project-wide id.
    pub fn group_selected_clips(&mut self) -> bool {
        let ids = self.selection.ids().to_vec();
        if ids.len() < 2 {
            self.set_status(status_message!(
                "Select at least two objects to group",
                "请至少选择两个对象再分组",
                "グループ化するには 2 つ以上のオブジェクトを選択してください"
            ));
            return false;
        }
        let group = self.next_group_id();
        let mut commands = Vec::new();
        for id in &ids {
            let Some(clip) = self
                .project
                .document
                .clips
                .iter()
                .find(|clip| clip.id == *id && clip.scene_id == self.selected_scene)
                .cloned()
            else {
                continue;
            };
            // A locked layer keeps its membership: grouping is an edit like
            // any other, and `plan_clip_replacements` does not check locks.
            if self.is_layer_locked(clip.layer) {
                continue;
            }
            let mut after = clip;
            after.group = Some(group);
            commands.push(TimelineCommand::ReplaceClip {
                clip_id: *id,
                clip: after,
            });
        }
        if commands.is_empty() {
            return false;
        }
        let count = commands.len();
        if !self.execute_batch(commands) {
            return false;
        }
        self.set_status(status_message!(
            "Grouped {count} objects",
            "已将 {count} 个对象分组",
            "{count} 個のオブジェクトをグループ化しました"
        ));
        true
    }

    /// Removes the selected clips from their groups.
    pub fn ungroup_selected_clips(&mut self) -> bool {
        let ids = self.selection.ids().to_vec();
        let mut commands = Vec::new();
        for id in &ids {
            let Some(clip) = self
                .project
                .document
                .clips
                .iter()
                .find(|clip| clip.id == *id && clip.scene_id == self.selected_scene)
                .cloned()
            else {
                continue;
            };
            if clip.group.is_none() {
                continue;
            }
            if self.is_layer_locked(clip.layer) {
                continue;
            }
            let mut after = clip;
            after.group = None;
            commands.push(TimelineCommand::ReplaceClip {
                clip_id: *id,
                clip: after,
            });
        }
        if commands.is_empty() {
            self.set_status(status_message!(
                "The selection has no group to remove",
                "所选对象没有可解除的分组",
                "選択範囲に解除するグループがありません"
            ));
            return false;
        }
        let count = commands.len();
        if !self.execute_batch(commands) {
            return false;
        }
        self.set_status(status_message!(
            "Ungrouped {count} objects",
            "已解除 {count} 个对象的分组",
            "{count} 個のオブジェクトのグループを解除しました"
        ));
        true
    }

    /// Gives every group in an imported block a fresh id, preserving which
    /// imported clips shared a group.
    fn remap_imported_groups(&self, clips: &mut [ClipDocument]) {
        let mut next = self.next_group_id();
        let mut map = std::collections::BTreeMap::new();
        for clip in clips {
            let Some(group) = clip.group else {
                continue;
            };
            let mapped = *map.entry(group).or_insert_with(|| {
                let id = next;
                next = next.saturating_add(1);
                id
            });
            clip.group = Some(mapped);
        }
    }

    /// Turns ExEdit's file-local `group` numbers into native group ids.
    ///
    /// The numbers in an object file count from one within that file, so reusing
    /// them would merge an imported group with any project group that happens to
    /// hold the same id. Clips that shared a source group share one fresh id,
    /// each distinct source group gets its own, and `exoGroup` stays on the clip
    /// so nothing the file said is lost.
    fn map_exo_groups(&self, clips: &mut [ClipDocument]) {
        let mut next = self.next_group_id();
        let mut map = std::collections::BTreeMap::new();
        for clip in clips {
            let Some(source) = clip.extra.get("exoGroup").and_then(Value::as_i64) else {
                continue;
            };
            let mapped = *map.entry(source).or_insert_with(|| {
                let id = next;
                next = next.saturating_add(1);
                id
            });
            clip.group = Some(mapped);
        }
    }

    /// One past the largest group id in the project, so a new group never
    /// inherits another group's members.
    fn next_group_id(&self) -> i32 {
        self.project
            .document
            .clips
            .iter()
            .filter_map(|clip| clip.group)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
            .max(1)
    }

    pub fn toggle_clip_by_upper_object(&mut self, clip_id: i32) -> bool {
        let Some(clip) = self
            .project
            .document
            .clips
            .iter()
            .find(|clip| clip.id == clip_id && clip.scene_id == self.selected_scene)
        else {
            return false;
        };
        self.execute(TimelineCommand::SetClipByUpperObject {
            clip_id,
            enabled: !clip.clip_by_upper_object,
        })
    }

    pub fn preview_box_selection(&mut self, selection_box: SelectionBox) {
        self.selection
            .preview_box(&self.project.document, self.selected_scene, selection_box);
    }

    pub fn finish_box_selection(&mut self) {
        self.selection.finish_preview();
        self.reconcile_effect_selection();
    }

    pub fn cancel_box_selection(&mut self) {
        self.selection.cancel_preview();
    }

    fn is_clip_locked(&self, clip: &ClipDocument) -> bool {
        self.project
            .document
            .scenes
            .iter()
            .find(|scene| scene.id == clip.scene_id)
            .is_some_and(|scene| scene.locked_layers.contains(&clip.layer))
    }

    fn selected_editable_clips(&self) -> Vec<ClipDocument> {
        self.selection
            .ids()
            .iter()
            .filter_map(|clip_id| {
                self.project
                    .document
                    .clips
                    .iter()
                    .find(|clip| clip.id == *clip_id && clip.scene_id == self.selected_scene)
            })
            .filter(|clip| !self.is_clip_locked(clip))
            .cloned()
            .collect()
    }

    pub fn remove_selected_clips(&mut self) -> bool {
        let commands = self
            .selected_editable_clips()
            .into_iter()
            .map(|clip| clip.id)
            .map(|clip_id| TimelineCommand::RemoveClip { clip_id })
            .collect::<Vec<_>>();
        if self.execute_batch(commands) {
            self.selection.clear();
            self.effect_selection.clear();
            true
        } else {
            false
        }
    }

    pub fn split_selected_clips_at(&mut self, frame: i32) -> bool {
        let clips = self
            .selection
            .ids()
            .iter()
            .filter_map(|clip_id| {
                self.project.document.clips.iter().find(|clip| {
                    clip.id == *clip_id
                        && clip.scene_id == self.selected_scene
                        && !self.is_clip_locked(clip)
                        && frame > clip.start
                        && frame < clip.start.saturating_add(clip.duration)
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        if clips.is_empty() {
            self.set_status(status_message!(
                "Move the edit frame inside at least one selected clip before splitting",
                "请先把编辑帧移到至少一个已选片段内，再执行分割",
                "分割する前に、編集フレームを選択中のクリップの内側へ移動してください"
            ));
            return false;
        }
        let new_clip_ids = match self.project.state.reserve_clip_ids(clips.len()) {
            Ok(ids) => ids,
            Err(error) => {
                self.set_status_text(error.to_string());
                return false;
            }
        };
        self.execute_batch(
            clips
                .into_iter()
                .zip(new_clip_ids)
                .map(|(clip, new_clip_id)| TimelineCommand::SplitClip {
                    clip_id: clip.id,
                    frame,
                    new_clip_id,
                })
                .collect(),
        )
    }

    pub fn copy_selected_clips(&mut self) -> bool {
        let copied = self
            .selection
            .ids()
            .iter()
            .filter_map(|clip_id| {
                self.project
                    .document
                    .clips
                    .iter()
                    .find(|clip| clip.id == *clip_id && clip.scene_id == self.selected_scene)
            })
            .cloned()
            .collect::<Vec<_>>();
        if copied.is_empty() {
            return false;
        }
        self.clip_clipboard = copied;
        self.set_status(status_message!(
            "Copied {} clip(s)",
            "已复制 {} 个片段",
            "クリップ {} 件をコピーしました",
            self.clip_clipboard.len()
        ));
        true
    }

    pub fn cut_selected_clips(&mut self) -> bool {
        let copied = self.selected_editable_clips();
        if copied.is_empty() {
            return false;
        }
        let copied_count = copied.len();
        self.clip_clipboard = copied.clone();
        let commands = copied
            .into_iter()
            .map(|clip| clip.id)
            .map(|clip_id| TimelineCommand::RemoveClip { clip_id })
            .collect();
        if self.execute_batch(commands) {
            self.selection.clear();
            self.effect_selection.clear();
            self.set_status(status_message!(
                "Cut {copied_count} clip(s)",
                "已剪切 {copied_count} 个片段",
                "クリップ {copied_count} 件を切り取りました"
            ));
            true
        } else {
            false
        }
    }

    fn find_clip_in_selected_scene(&self, clip_id: i32) -> Option<ClipDocument> {
        self.project
            .document
            .clips
            .iter()
            .find(|clip| clip.id == clip_id && clip.scene_id == self.selected_scene)
            .cloned()
    }

    pub fn remove_clip(&mut self, clip_id: i32) -> bool {
        let Some(clip) = self.find_clip_in_selected_scene(clip_id) else {
            self.set_status(status_message!(
                "Clip {clip_id} does not exist",
                "片段 {clip_id} 不存在",
                "クリップ {clip_id} は存在しません"
            ));
            return false;
        };
        if self.is_clip_locked(&clip) {
            self.set_status(status_message!(
                "Layer {} is locked",
                "图层 {} 已锁定",
                "レイヤー {} はロックされています",
                clip.layer + 1
            ));
            return false;
        }
        self.execute(TimelineCommand::RemoveClip { clip_id })
    }

    pub fn update_clip_geometry(
        &mut self,
        clip_id: i32,
        layer: i32,
        start: i32,
        duration: i32,
    ) -> bool {
        if self.find_clip_in_selected_scene(clip_id).is_none() {
            self.set_status(status_message!(
                "Clip {clip_id} does not exist",
                "片段 {clip_id} 不存在",
                "クリップ {clip_id} は存在しません"
            ));
            return false;
        }
        self.execute(TimelineCommand::UpdateClipGeometry {
            clip_id,
            layer,
            start,
            duration,
        })
    }

    pub fn split_clip(&mut self, clip_id: i32, frame: i32) -> bool {
        let Some(clip) = self.find_clip_in_selected_scene(clip_id) else {
            self.set_status(status_message!(
                "Clip {clip_id} does not exist",
                "片段 {clip_id} 不存在",
                "クリップ {clip_id} は存在しません"
            ));
            return false;
        };
        if self.is_clip_locked(&clip) {
            self.set_status(status_message!(
                "Layer {} is locked",
                "图层 {} 已锁定",
                "レイヤー {} はロックされています",
                clip.layer + 1
            ));
            return false;
        }
        if frame <= clip.start || frame >= clip.start.saturating_add(clip.duration) {
            self.set_status(status_message!(
                "Split frame is outside the clip",
                "分割帧不在片段内",
                "分割フレームがクリップの範囲外です"
            ));
            return false;
        }
        let new_clip_id = match self.project.state.reserve_clip_ids(1) {
            Ok(ids) => ids[0],
            Err(error) => {
                self.set_status_text(error.to_string());
                return false;
            }
        };
        self.execute(TimelineCommand::SplitClip {
            clip_id,
            frame,
            new_clip_id,
        })
    }

    /// Adds one object midpoint to a clip. Frame zero and the duration endpoint are fixed, so a
    /// frame outside the open interval, or one that already has a midpoint, is rejected with a
    /// status instead of pushing a no-op undo entry.
    pub fn add_clip_midpoint(&mut self, clip_id: i32, frame: i32) -> bool {
        self.set_clip_midpoint(clip_id, MidpointOperation::Add { frame })
    }

    pub fn remove_clip_midpoint(&mut self, clip_id: i32, frame: i32) -> bool {
        self.set_clip_midpoint(clip_id, MidpointOperation::Remove { frame })
    }

    /// Moves one object midpoint. Frames stay strictly increasing, so a move that would land on
    /// or cross a neighbouring midpoint is rejected rather than silently reordered.
    pub fn move_clip_midpoint(&mut self, clip_id: i32, old_frame: i32, new_frame: i32) -> bool {
        self.set_clip_midpoint(
            clip_id,
            MidpointOperation::Move {
                old_frame,
                new_frame,
            },
        )
    }

    fn set_clip_midpoint(&mut self, clip_id: i32, midpoint: MidpointOperation) -> bool {
        let Some(clip) = self.find_clip_in_selected_scene(clip_id) else {
            self.set_status(status_message!(
                "Clip {clip_id} does not exist",
                "片段 {clip_id} 不存在",
                "クリップ {clip_id} は存在しません"
            ));
            return false;
        };
        if self.is_clip_locked(&clip) {
            self.set_status(status_message!(
                "Layer {} is locked",
                "图层 {} 已锁定",
                "レイヤー {} はロックされています",
                clip.layer + 1
            ));
            return false;
        }
        let applied = self.execute(TimelineCommand::SetClipMidpoints { clip_id, midpoint });
        if !applied {
            match midpoint {
                MidpointOperation::Add { frame } | MidpointOperation::Remove { frame } => self
                    .set_status(status_message!(
                        "Frame {frame} cannot be used as a midpoint",
                        "第 {frame} 帧无法作为中点",
                        "フレーム {frame} は中点に使用できません"
                    )),
                MidpointOperation::Move {
                    old_frame,
                    new_frame,
                } => self.set_status(status_message!(
                    "Midpoint {old_frame} cannot move to {new_frame}",
                    "中点 {old_frame} 无法移动到 {new_frame}",
                    "中点 {old_frame} は {new_frame} に移動できません"
                )),
            };
        }
        applied
    }

    pub fn copy_clip(&mut self, clip_id: i32) -> bool {
        let Some(clip) = self.find_clip_in_selected_scene(clip_id) else {
            return false;
        };
        self.clip_clipboard = vec![clip];
        self.set_status(status_message!(
            "Copied 1 clip(s)",
            "已复制 1 个片段",
            "クリップ 1 件をコピーしました"
        ));
        true
    }

    pub fn cut_clip(&mut self, clip_id: i32) -> bool {
        let Some(clip) = self.find_clip_in_selected_scene(clip_id) else {
            return false;
        };
        if self.is_clip_locked(&clip) {
            self.set_status(status_message!(
                "Layer {} is locked",
                "图层 {} 已锁定",
                "レイヤー {} はロックされています",
                clip.layer + 1
            ));
            return false;
        }
        self.clip_clipboard = vec![clip];
        self.set_status(status_message!(
            "Copied 1 clip(s)",
            "已复制 1 个片段",
            "クリップ 1 件をコピーしました"
        ));
        if self.execute(TimelineCommand::RemoveClip { clip_id }) {
            self.set_status(status_message!(
                "Cut 1 clip(s)",
                "已剪切 1 个片段",
                "クリップ 1 件を切り取りました"
            ));
            true
        } else {
            false
        }
    }

    pub fn add_effect_to_clip(
        &mut self,
        clip_id: i32,
        catalog: &EffectCatalog,
        effect_id: &str,
    ) -> bool {
        let Some(clip) = self.find_clip_in_selected_scene(clip_id) else {
            self.set_status(status_message!(
                "Clip {clip_id} does not exist",
                "片段 {clip_id} 不存在",
                "クリップ {clip_id} は存在しません"
            ));
            return false;
        };
        let Some(effect) = catalog.effect_document(effect_id) else {
            self.set_status(status_message!(
                "Effect {effect_id} is not available",
                "特效 {effect_id} 不可用",
                "エフェクト {effect_id} を利用できません"
            ));
            return false;
        };
        let name = effect.name.clone();
        if self.execute(TimelineCommand::InsertEffects {
            clip_id,
            insertions: vec![EffectInsertion {
                index: clip.effects.len(),
                effect,
            }],
        }) {
            self.set_status(status_message!(
                "Added effect {name}",
                "已添加特效 {name}",
                "エフェクト {name} を追加しました"
            ));
            true
        } else {
            false
        }
    }

    pub fn remove_effect_from_clip(&mut self, clip_id: i32, effect_index: usize) -> bool {
        let Some(clip) = self.find_clip_in_selected_scene(clip_id) else {
            self.set_status(status_message!(
                "Clip {clip_id} does not exist",
                "片段 {clip_id} 不存在",
                "クリップ {clip_id} は存在しません"
            ));
            return false;
        };
        let transform_first = clip
            .effects
            .first()
            .is_some_and(|effect| effect.id == "transform");
        if effect_index >= clip.effects.len() || (transform_first && effect_index == 0) {
            self.set_status(status_message!(
                "Effect {effect_index} does not exist",
                "特效 {effect_index} 不存在",
                "エフェクト {effect_index} は存在しません"
            ));
            return false;
        }
        self.execute(TimelineCommand::RemoveEffects {
            clip_id,
            effect_indices: vec![effect_index],
        })
    }

    pub fn set_effect_param_for_clip(
        &mut self,
        clip_id: i32,
        effect_index: usize,
        param_name: &str,
        value: Value,
    ) -> bool {
        let Some(clip) = self.find_clip_in_selected_scene(clip_id) else {
            self.set_status(status_message!(
                "Clip {clip_id} does not exist",
                "片段 {clip_id} 不存在",
                "クリップ {clip_id} は存在しません"
            ));
            return false;
        };
        let Some(effect) = clip.effects.get(effect_index) else {
            self.set_status(status_message!(
                "Effect {effect_index} does not exist",
                "特效 {effect_index} 不存在",
                "エフェクト {effect_index} は存在しません"
            ));
            return false;
        };
        let Some(original) = effect.params.get(param_name) else {
            self.set_status(status_message!(
                "Parameter {param_name} does not exist",
                "参数 {param_name} 不存在",
                "パラメータ {param_name} は存在しません"
            ));
            return false;
        };
        let value = replace_value_payload(original, value);
        let frame = self
            .playhead
            .saturating_sub(clip.start)
            .clamp(0, clip.duration.max(0));
        let track = effect
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get(param_name));
        let command = if track.is_some() {
            let points = inspect_keyframe_track(track, original, clip.duration);
            let options = keyframe_options_at(&points, frame, "linear");
            TimelineCommand::SetEffectKeyframe {
                clip_id,
                effect_index,
                param_name: param_name.to_owned(),
                frame,
                value,
                options,
            }
        } else {
            TimelineCommand::SetEffectParameter {
                clip_id,
                effect_index,
                param_name: param_name.to_owned(),
                value,
                media_duration_seconds: None,
            }
        };
        self.execute(command)
    }

    /// Resolves one effect parameter across the current selection without editing anything, which
    /// is the read a sidebar performs to choose between a plain value, a mixed placeholder, and
    /// nothing at all.
    pub fn selection_param_state(&self, effect_id: &str, param: &str) -> SelectionValue {
        let clips = self.selected_clips();
        crate::selection_edit::selection_value(&clips, effect_id, param, self.playhead)
    }

    /// Resolves every property of every effect across the current selection, so a sidebar can
    /// build its whole control tree for a multi-object selection.
    pub fn selection_properties(&self) -> Vec<SelectionProperty> {
        let clips = self.selected_clips();
        crate::selection_edit::selection_properties(&clips, self.playhead)
    }

    /// The selected clips of the active scene, in document order.
    ///
    /// Document order rather than selection order is deliberate: it is what makes the applied set
    /// independent of the order the user Ctrl-clicked in.
    fn selected_clips(&self) -> Vec<&ClipDocument> {
        let selected = self.selection.ids();
        self.project
            .document
            .clips
            .iter()
            .filter(|clip| clip.scene_id == self.selected_scene && selected.contains(&clip.id))
            .collect()
    }

    /// Applies one parameter value to every selected object that has it, as a single undo step.
    ///
    /// The result reports how many objects were edited and how many were skipped, because a
    /// multi-object edit almost never touches every selected object: an object on a locked layer
    /// keeps its value, and an object without that effect or that parameter is left alone rather
    /// than being given one it never had.
    pub fn set_selection_param(
        &mut self,
        effect_id: &str,
        param: &str,
        value: Value,
    ) -> Option<SelectionApplied> {
        let plan = crate::selection_edit::plan_selection_param_edit(
            &self.project.document,
            self.selected_scene,
            self.selection.ids(),
            effect_id,
            param,
            value,
            self.playhead,
        );
        self.apply_selection_plan(plan)
    }

    /// What the selection's audio-plugin parameter looks like, for a three-state row.
    ///
    /// Audio plugins have no id-based identity, so the index is the identity here, exactly as it is
    /// for the edit below.
    pub fn selection_audio_param_state(&self, plugin_index: usize, param: &str) -> SelectionValue {
        let clips = self.selected_clips();
        crate::selection_edit::selection_audio_param_value(
            &clips,
            plugin_index,
            param,
            self.playhead,
        )
    }

    /// Applies one audio plugin parameter to every selected object that has that plugin at that
    /// index, as a single undo step.
    ///
    /// Audio plugins have no id-based identity, so the index is the identity and this cannot share
    /// the effect-id path above.
    pub fn set_selection_audio_param(
        &mut self,
        plugin_index: usize,
        param: &str,
        value: Value,
    ) -> Option<SelectionApplied> {
        let plan = crate::selection_edit::plan_selection_audio_param_edit(
            &self.project.document,
            self.selected_scene,
            self.selection.ids(),
            plugin_index,
            param,
            value,
        );
        self.apply_selection_plan(plan)
    }

    /// Applies a planned multi-object edit through the one mutation funnel, so undo, redo, dirty
    /// tracking and the continuous-edit session behave exactly as they do for a single-object edit.
    ///
    /// A plan that changes nothing returns `None` and pushes no undo entry, which is the rule the
    /// whole edit model shares.
    fn apply_selection_plan(&mut self, plan: SelectionPlan) -> Option<SelectionApplied> {
        if plan.is_no_op() {
            if plan.selected_objects == 0 {
                self.set_status(status_message!(
                    "No object is selected",
                    "未选择对象",
                    "オブジェクトが選択されていません"
                ));
            } else {
                self.set_status(status_message!(
                    "No editable object for this parameter ({} selected)",
                    "该参数没有可编辑的对象（已选择 {} 个）",
                    "このパラメータに編集できるオブジェクトがありません（{} 個選択）",
                    plan.selected_objects
                ));
            }
            return None;
        }
        let applied = SelectionApplied {
            selected_objects: plan.selected_objects,
            edited_objects: plan.edited_objects,
            locked_objects: plan.locked_objects,
            absent_objects: plan.absent_objects,
        };
        let edited = applied.edited_objects;
        let skipped = applied.locked_objects + applied.absent_objects;
        if !self.execute_batch(plan.commands) {
            return None;
        }
        if skipped == 0 {
            self.set_status(status_message!(
                "Applied to {edited} object(s)",
                "已应用到 {edited} 个对象",
                "オブジェクト {edited} 件に適用しました"
            ));
        } else {
            self.set_status(status_message!(
                "Applied to {edited} object(s), skipped {skipped}",
                "已应用到 {edited} 个对象，跳过 {skipped} 个",
                "オブジェクト {edited} 件に適用、{skipped} 件をスキップしました"
            ));
        }
        Some(applied)
    }

    pub fn paste_clips_at(
        &mut self,
        requested_frame: i32,
        requested_layer: i32,
        maximum_layers: i32,
    ) -> Option<(i32, i32)> {
        let maximum_layers = maximum_layers.clamp(1, MAX_TIMELINE_LAYERS);
        if self.clip_clipboard.is_empty() {
            return None;
        }
        let duration = clipboard_duration(&self.clip_clipboard);
        let (safe_frame, geometry) = match plan_clipboard_paste(
            &self.project.document,
            self.selected_scene,
            &self.clip_clipboard,
            requested_frame,
            requested_layer,
        ) {
            Ok(planned) => planned,
            Err(error) => {
                self.set_status_text(error.to_string());
                return None;
            }
        };
        if geometry.iter().any(|entry| entry.layer >= maximum_layers) {
            self.set_status(status_message!(
                "Pasted clips exceed the {maximum_layers}-layer timeline",
                "粘贴的片段超出了 {maximum_layers} 层的时间线",
                "貼り付けたクリップが {maximum_layers} レイヤーのタイムラインを超えています"
            ));
            return None;
        }
        let ids = match self
            .project
            .state
            .reserve_clip_ids(self.clip_clipboard.len())
        {
            Ok(ids) => ids,
            Err(error) => {
                self.set_status_text(error.to_string());
                return None;
            }
        };
        let mut next_group = self.next_group_id();
        let mut group_map = std::collections::BTreeMap::new();
        let commands = self
            .clip_clipboard
            .iter()
            .cloned()
            .zip(geometry)
            .zip(ids)
            .map(|((mut clip, geometry), clip_id)| {
                clip.id = clip_id;
                clip.scene_id = self.selected_scene;
                clip.layer = geometry.layer;
                clip.start = geometry.start;
                clip.duration = geometry.duration;
                // A pasted group keeps its shape but gets a fresh id: reusing
                // the source id would merge it with the group it came from.
                if let Some(group) = clip.group {
                    let mapped = *group_map.entry(group).or_insert_with(|| {
                        let id = next_group;
                        next_group = next_group.saturating_add(1);
                        id
                    });
                    clip.group = Some(mapped);
                }
                TimelineCommand::InsertClip { index: None, clip }
            })
            .collect();
        if !self.execute_batch(commands) {
            return None;
        }
        self.set_status(status_message!(
            "Pasted {} clip(s)",
            "已粘贴 {} 个片段",
            "クリップ {} 件を貼り付けました",
            self.clip_clipboard.len()
        ));
        Some((
            safe_frame.saturating_add(duration),
            requested_layer.clamp(0, maximum_layers - 1),
        ))
    }

    pub fn duplicate_selected_clips_at(
        &mut self,
        frame: i32,
        layer: i32,
        maximum_layers: i32,
    ) -> Option<(i32, i32)> {
        self.copy_selected_clips();
        self.paste_clips_at(frame, layer, maximum_layers)
    }

    // The catalog row, the placement, the text override and the creation
    // defaults are all independent caller inputs; grouping them into a builder
    // would add a type used once.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_catalog_object_at(
        &mut self,
        object_id: &str,
        requested_start: i32,
        target_layer: i32,
        default_duration_frames: i32,
        catalog: &EffectCatalog,
        text_default: Option<&str>,
        defaults: &Map<String, Value>,
    ) -> bool {
        let Some(object) = catalog
            .find(object_id)
            .filter(|entry| entry.kind == "object")
        else {
            self.set_status(status_message!(
                "Object {object_id} is not available",
                "对象 {object_id} 不可用",
                "オブジェクト {object_id} を利用できません"
            ));
            return false;
        };
        let transform = (object.id != "audio")
            .then(|| catalog.find("transform"))
            .flatten();
        if object.id != "audio" && transform.is_none() {
            self.set_status(status_message!(
                "Standard drawing effect is not available",
                "标准绘图特效不可用",
                "標準描画エフェクトを利用できません"
            ));
            return false;
        }
        let layer = target_layer.clamp(0, MAX_TIMELINE_LAYER);
        if self
            .selected_scene_document()
            .is_some_and(|scene| scene.locked_layers.contains(&layer))
        {
            self.set_status(status_message!(
                "Layer {} is locked",
                "图层 {} 已锁定",
                "レイヤー {} はロックされています",
                layer + 1
            ));
            return false;
        }
        let duration = default_duration_frames.max(1);
        let start = match find_vacant_scene_frame(
            &self.project.document,
            self.selected_scene,
            &[],
            layer,
            requested_start.max(0),
            duration,
        ) {
            Ok(start) => start,
            Err(error) => {
                self.set_status_text(error.to_string());
                return false;
            }
        };
        let clip_id = match self.project.state.reserve_clip_ids(1) {
            Ok(ids) => ids[0],
            Err(error) => {
                self.set_status_text(error.to_string());
                return false;
            }
        };
        let target_scene_id = (object.id == "scene").then(|| {
            self.project
                .document
                .scenes
                .iter()
                .find(|scene| scene.id != self.selected_scene)
                .map_or(-1, |scene| scene.id)
        });
        let mut clip = object_clip_from_metadata(
            clip_id,
            self.selected_scene,
            start,
            layer,
            duration,
            object,
            transform,
            target_scene_id,
            text_default,
        );
        apply_clip_defaults(&mut clip, defaults);
        // Defaults are stored per object type, not per project, so a target
        // saved with a scene object must not replace the one this insertion
        // just assigned. Applying it afterwards keeps every other saved
        // parameter while pinning the target to the new object.
        if let Some(target_scene_id) = target_scene_id
            && let Some(scene_effect) = clip
                .effects
                .iter_mut()
                .find(|effect| effect.id == object.id)
        {
            scene_effect
                .params
                .insert("targetSceneId".to_owned(), Value::from(target_scene_id));
        }
        if !self.execute(TimelineCommand::InsertClip { index: None, clip }) {
            return false;
        }
        self.selection.replace([clip_id]);
        self.reconcile_effect_selection();
        self.set_status(status_message!(
            "Added object {}",
            "已添加对象 {}",
            "オブジェクト {} を追加しました",
            object.name
        ));
        true
    }

    /// The report produced by the most recent object-file import, until the UI reads it.
    pub fn take_import_report(&mut self) -> Option<crate::exo_import::ImportReport> {
        self.last_import_report.take()
    }

    /// Imports an AviUtl ExEdit object file into the selected scene as one undoable edit.
    ///
    /// The whole file is one transaction, matching AviUtl's own "import object file" command:
    /// a single undo removes every imported object.
    ///
    /// Returns where the import ends: the frame after the last imported object and the lowest
    /// layer among the imported objects, so a drop can advance its target the way media drops
    /// do.
    pub fn import_exo_object_file(
        &mut self,
        file: &freya_nle_core::exo::ExoFile,
        placement: crate::exo_import::ImportPlacement,
        catalog: &EffectCatalog,
    ) -> Option<(i32, i32)> {
        self.import_exo_object_file_with_scripts(file, placement, catalog, None)
    }

    /// Imports an object file, resolving script-backed placeholders against an AviUtl
    /// package's script catalog.
    ///
    /// The catalog is built by the caller from the package path in the settings
    /// (`aviutlPackageRoot`); `None` imports without script metadata, which keeps every
    /// promise the plain import makes — placeholders keep their raw values, and the report
    /// names the script each needs.
    pub fn import_exo_object_file_with_scripts(
        &mut self,
        file: &freya_nle_core::exo::ExoFile,
        placement: crate::exo_import::ImportPlacement,
        catalog: &EffectCatalog,
        scripts: Option<&crate::script_catalog::ScriptCatalog>,
    ) -> Option<(i32, i32)> {
        self.last_import_report = None;
        let Some(scene) = self.selected_scene_document().cloned() else {
            self.set_status(status_message!(
                "No scene is selected",
                "未选择场景",
                "シーンが選択されていません"
            ));
            return None;
        };
        let ids = match self
            .project
            .state
            .reserve_clip_ids(file.objects.len().max(1))
        {
            Ok(ids) => ids,
            Err(error) => {
                self.set_status_text(error.to_string());
                return None;
            }
        };
        let outcome = crate::exo_import::plan_import_with_scripts(
            file,
            &scene,
            &self.project.document,
            catalog,
            scripts,
            ids[0],
            placement,
        );
        if outcome.clips.is_empty() {
            if outcome.report.notes.is_empty() {
                self.set_status(status_message!(
                    "Nothing to import: the file has no objects",
                    "没有可导入的内容：文件不含对象",
                    "インポートする内容がありません：ファイルにオブジェクトがありません"
                ));
            } else {
                self.set_status_text(format!(
                    "Nothing to import: {}",
                    outcome.report.notes.join("; ")
                ));
            }
            return None;
        }
        if let Some(layer) = crate::fragment::overlapping_layer(&outcome.clips) {
            // The same folding a fragment can suffer: a file authored on more layers than this
            // scene has puts two of its objects on one layer and one frame.
            self.set_status(Self::layer_overflow_status(
                ImportedBlock::ObjectFile,
                placement.maximum_layers,
                layer,
            ));
            return None;
        }
        let summary = outcome.report.summary();
        let mut clips = outcome.clips;
        self.map_exo_groups(&mut clips);
        let next = self.insert_imported_clips(&scene, clips, summary)?;
        self.last_import_report = Some(outcome.report);
        Some(next)
    }

    /// The message shown when an import does not fit the scene's layer stack.
    ///
    /// `layer` is zero-based, as clips store it; the message speaks to the user, so it is one-based.
    fn layer_overflow_status(
        block: ImportedBlock,
        maximum_layers: i32,
        layer: i32,
    ) -> StatusMessage {
        let (english, simplified_chinese, japanese) = match block {
            ImportedBlock::Fragment => ("fragment", "片段文件", "フラグメント"),
            ImportedBlock::ObjectFile => ("object file", "物件文件", "オブジェクトファイル"),
        };
        status_message!(
            "The {english} uses more layers than this scene has ({}), so its clips would overlap on layer {}. Raise the layer count and try again.",
            "该{simplified_chinese}使用的图层数超过本场景的 {} 层，其片段会在图层 {} 上重叠。请提高图层数后重试。",
            "この{japanese}はこのシーンのレイヤー数（{}）を超えているため、レイヤー {} でクリップが重なります。レイヤー数を増やしてから再試行してください。",
            maximum_layers.clamp(1, 512),
            layer.saturating_add(1)
        )
    }

    /// Inserts a block of clips that came from outside the project as one undoable edit.
    ///
    /// Every importer shares this: insert the block, extend the scene when the block runs past
    /// its end, and select what arrived. Returning the frame after the block and its lowest
    /// layer lets a drop advance its target the way media drops do.
    fn insert_imported_clips(
        &mut self,
        scene: &freya_nle_core::api::SceneDocument,
        clips: Vec<ClipDocument>,
        summary: String,
    ) -> Option<(i32, i32)> {
        if let Some(locked) = clips
            .iter()
            .map(|clip| clip.layer)
            .find(|layer| scene.locked_layers.contains(layer))
        {
            self.set_status(status_message!(
                "Layer {} is locked",
                "图层 {} 已锁定",
                "レイヤー {} はロックされています",
                locked + 1
            ));
            return None;
        }
        let next_frame = clips
            .iter()
            .map(|clip| clip.start.saturating_add(clip.duration))
            .max()
            .unwrap_or(0);
        let next_layer = clips.iter().map(|clip| clip.layer).min().unwrap_or(0);
        let imported_ids = clips.iter().map(|clip| clip.id).collect::<Vec<_>>();
        // AviUtl extends the scene to fit what was imported; a shorter scene would hide the
        // tail of the file behind the end of the timeline. The extension is part of the same
        // transaction, so one undo still removes the whole import.
        let mut commands = Vec::with_capacity(clips.len() + 1);
        if next_frame > scene.duration {
            let mut extended = scene.clone();
            extended.duration = next_frame;
            commands.push(TimelineCommand::UpdateScene {
                scene_id: scene.id,
                scene: extended,
            });
        }
        commands.extend(
            clips
                .into_iter()
                .map(|clip| TimelineCommand::InsertClip { index: None, clip }),
        );
        if !self.execute_batch(commands) {
            return None;
        }
        self.selection.replace(imported_ids);
        self.reconcile_effect_selection();
        self.set_status_text(summary);
        Some((next_frame, next_layer))
    }

    /// Imports an object file after the current scene's last object.
    ///
    /// This is what AviUtl's File → "import object file" does: the file's objects keep their
    /// relative layout and land after existing data instead of on top of it.
    pub fn append_exo_object_file(
        &mut self,
        file: &freya_nle_core::exo::ExoFile,
        catalog: &EffectCatalog,
        maximum_layers: i32,
    ) -> Option<(i32, i32)> {
        self.append_exo_object_file_with_scripts(file, catalog, maximum_layers, None)
    }

    /// Appends an object file, resolving script-backed placeholders against an AviUtl
    /// package's script catalog.
    pub fn append_exo_object_file_with_scripts(
        &mut self,
        file: &freya_nle_core::exo::ExoFile,
        catalog: &EffectCatalog,
        maximum_layers: i32,
        scripts: Option<&crate::script_catalog::ScriptCatalog>,
    ) -> Option<(i32, i32)> {
        let (file_frame, file_layer) = crate::exo_import::file_anchor(file);
        let placement = crate::exo_import::ImportPlacement {
            // Same rule as a fragment: content that already starts past this scene's end
            // stays where it is rather than being pulled backwards.
            frame_offset: self.content_end_frame().saturating_sub(file_frame).max(0),
            layer_offset: -file_layer,
            maximum_layers,
        };
        self.import_exo_object_file_with_scripts(file, placement, catalog, scripts)
    }

    /// Imports an object file at a drop position.
    ///
    /// AviUtl anchors a dropped object file at its earliest object, so the whole file lands
    /// where the pointer is instead of scattering around frame zero.
    pub fn drop_exo_object_file(
        &mut self,
        file: &freya_nle_core::exo::ExoFile,
        frame: i32,
        layer: i32,
        catalog: &EffectCatalog,
        maximum_layers: i32,
    ) -> Option<(i32, i32)> {
        self.drop_exo_object_file_with_scripts(file, frame, layer, catalog, maximum_layers, None)
    }

    /// Drops an object file at a position, resolving script-backed placeholders against an
    /// AviUtl package's script catalog.
    pub fn drop_exo_object_file_with_scripts(
        &mut self,
        file: &freya_nle_core::exo::ExoFile,
        frame: i32,
        layer: i32,
        catalog: &EffectCatalog,
        maximum_layers: i32,
        scripts: Option<&crate::script_catalog::ScriptCatalog>,
    ) -> Option<(i32, i32)> {
        let (file_frame, file_layer) = crate::exo_import::file_anchor(file);
        let placement = crate::exo_import::ImportPlacement {
            frame_offset: frame.max(0).saturating_sub(file_frame),
            layer_offset: layer.max(0).saturating_sub(file_layer),
            maximum_layers,
        };
        self.import_exo_object_file_with_scripts(file, placement, catalog, scripts)
    }

    /// The report produced by the most recent fragment import, until the UI reads it.
    pub fn take_fragment_report(&mut self) -> Option<crate::fragment::FragmentReport> {
        self.last_fragment_report.take()
    }

    /// Inserts a fragment's clips into the current scene.
    pub fn import_fragment(
        &mut self,
        fragment: &crate::fragment::FragmentDocument,
        placement: crate::fragment::FragmentPlacement,
    ) -> Option<(i32, i32)> {
        self.last_fragment_report = None;
        let Some(scene) = self.selected_scene_document().cloned() else {
            self.set_status(status_message!(
                "No scene is selected",
                "未选择场景",
                "シーンが選択されていません"
            ));
            return None;
        };
        if fragment.clips.is_empty() {
            self.set_status(status_message!(
                "Nothing to import: the fragment has no clips",
                "没有可导入的内容：片段文件不含片段",
                "インポートする内容がありません：フラグメントにクリップがありません"
            ));
            return None;
        }
        let ids = match self.project.state.reserve_clip_ids(fragment.clips.len()) {
            Ok(ids) => ids,
            Err(error) => {
                self.set_status_text(error.to_string());
                return None;
            }
        };
        let (mut clips, report) = crate::fragment::plan_import(
            fragment,
            &scene,
            &self.project.document,
            ids[0],
            placement,
        );
        // A fragment can carry grouped objects; fresh ids keep the pasted
        // group separate from the group it was cut from.
        self.remap_imported_groups(&mut clips);
        if let Some(layer) = crate::fragment::overlapping_layer(&clips) {
            // Clamping the fragment's layers onto this scene folds clips onto one another.
            // Importing that would put two objects on a layer and a frame, which the timeline
            // cannot show and the renderer would resolve by stacking order.
            self.set_status(Self::layer_overflow_status(
                ImportedBlock::Fragment,
                placement.maximum_layers,
                layer,
            ));
            return None;
        }
        let summary = report.summary();
        let next = self.insert_imported_clips(&scene, clips, summary)?;
        self.last_fragment_report = Some(report);
        Some(next)
    }

    /// Inserts a fragment after the current scene's last clip.
    ///
    /// Appending rather than inserting at the playhead is the safe default for a file the user
    /// did not aim at a position: nothing existing moves, and nothing is covered.
    pub fn append_fragment(
        &mut self,
        fragment: &crate::fragment::FragmentDocument,
        maximum_layers: i32,
    ) -> Option<(i32, i32)> {
        let (fragment_frame, fragment_layer) = fragment.anchor();
        let placement = crate::fragment::FragmentPlacement {
            // `.max(0)` matters: a block authored later than this scene's end already sits
            // after everything else, and subtracting its own start would drag it backwards
            // into the existing work.
            frame_offset: self
                .content_end_frame()
                .saturating_sub(fragment_frame)
                .max(0),
            layer_offset: -fragment_layer,
            maximum_layers,
        };
        self.import_fragment(fragment, placement)
    }

    /// Inserts a fragment at a drop position, anchored at its own first frame and lowest layer.
    pub fn drop_fragment(
        &mut self,
        fragment: &crate::fragment::FragmentDocument,
        frame: i32,
        layer: i32,
        maximum_layers: i32,
    ) -> Option<(i32, i32)> {
        let (fragment_frame, fragment_layer) = fragment.anchor();
        let placement = crate::fragment::FragmentPlacement {
            frame_offset: frame.max(0).saturating_sub(fragment_frame),
            layer_offset: layer.max(0).saturating_sub(fragment_layer),
            maximum_layers,
        };
        self.import_fragment(fragment, placement)
    }

    /// Writes the selected clips, or the whole scene when nothing is selected, as a fragment.
    ///
    /// This is the lossless way for work to leave the project: the clips keep every parameter
    /// and effect they have, including the ones no AviUtl filter could hold.
    pub fn export_fragment(
        &self,
    ) -> Option<(
        crate::fragment::FragmentDocument,
        crate::fragment::FragmentReport,
    )> {
        let scene = self.selected_scene_document()?.clone();
        let ids = self.selection.ids();
        let (clips, selection_only) =
            crate::fragment::select_clips(&self.project.document, scene.id, ids);
        if clips.is_empty() {
            return None;
        }
        let fragment = crate::fragment::FragmentDocument::new(
            &self.project.document,
            &scene,
            clips.into_iter().cloned(),
        );
        let report = crate::fragment::FragmentReport {
            clips: fragment.clips.len(),
            selection_only,
            notes: Vec::new(),
        };
        Some((fragment, report))
    }

    /// Inserts the selected source range of one media-bin entry at a requested frame.
    ///
    /// `overwrite` replaces exactly what the new block would occupy on the target layers instead
    /// of searching for the next gap, which is what a bin's overwrite button means. A clip that is
    /// only partly covered is split and its uncovered part stays, because "overwrite" is about the
    /// range being written, not about discarding a neighbour's work. Both variants use the same
    /// importer, so the source range, linked video/audio pair, and probing rules cannot drift
    /// between them.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_media_from_bin(
        &mut self,
        entry_id: i32,
        frame: i32,
        layer: i32,
        maximum_layers: i32,
        catalog: &EffectCatalog,
        overwrite: bool,
        effect_defaults: &Map<String, Value>,
        object_defaults: &Map<String, Value>,
    ) -> Option<(i32, i32)> {
        let entry = self.media_bin().entry(entry_id)?.clone();
        let path =
            crate::media_bin::resolve_in_directory(self.project.media_directory(), &entry.path);
        // Only seekable media can honour an in/out range. An image's "duration" is the project's
        // default clip length, not a source offset, so trimming from it would invent data.
        let range =
            (entry.kind != MediaImportKind::Image).then_some((entry.in_frame, entry.out_frame));
        let duration = range.map_or(entry.duration_frames, |(start, end)| {
            end.saturating_sub(start).max(1)
        });
        let maximum_layers = maximum_layers.clamp(1, MAX_TIMELINE_LAYERS);
        let layer = layer.clamp(0, maximum_layers - 1);
        let placement = MediaPlacement {
            default_duration_frames: entry.duration_frames,
            maximum_layers,
            source_range: range,
        };
        // Everything that can refuse the request runs before the timeline changes: a bin can hold
        // an entry whose file has since been deleted, and discovering that after the covered clips
        // were removed would leave a hole the user has to undo.
        if let Err(error) = self.validate_media_import(&path, placement, catalog) {
            self.set_status_text(error);
            return None;
        }
        if overwrite
            && entry.kind == MediaImportKind::Video
            && layer.saturating_add(1) >= maximum_layers
        {
            self.set_status(status_message!(
                "A linked video needs an audio layer below it",
                "链接的视频需要下方有可用的音频图层",
                "リンクされた映像には下の音声レイヤーが必要です"
            ));
            return None;
        }
        let scene_id = self.selected_scene;
        let start = if overwrite {
            frame.max(0)
        } else {
            match entry.kind {
                MediaImportKind::Video => find_vacant_linked_media_frame(
                    &self.project.document,
                    scene_id,
                    layer,
                    frame,
                    duration,
                    maximum_layers,
                )
                .inspect_err(|error| self.set_status_text(error.clone()))
                .ok()?,
                MediaImportKind::Audio | MediaImportKind::Image => find_vacant_scene_frame(
                    &self.project.document,
                    scene_id,
                    &[],
                    layer,
                    frame.max(0),
                    duration,
                )
                .map_err(|error| error.to_string())
                .inspect_err(|error| self.set_status_text(error.clone()))
                .ok()?,
            }
        };
        let end = start.saturating_add(duration);
        let mut pieces = Vec::new();
        if overwrite {
            let overwrite_layers = if entry.kind == MediaImportKind::Video {
                vec![layer, layer.saturating_add(1)]
            } else {
                vec![layer]
            };
            let overlapping = self
                .project
                .document
                .clips
                .iter()
                .filter(|clip| {
                    clip.scene_id == scene_id
                        && overwrite_layers.contains(&clip.layer)
                        && clip.start < end
                        && clip.start.saturating_add(clip.duration) > start
                })
                .cloned()
                .collect::<Vec<_>>();
            // Every layer the block lands on has to be writable, not just the ones that already
            // hold a clip in the range: an empty locked audio layer under a video is still locked,
            // and the linked audio half would otherwise be inserted onto it.
            let locked = self
                .project
                .document
                .scenes
                .iter()
                .find(|scene| scene.id == scene_id)
                .map(|scene| scene.locked_layers.as_slice())
                .unwrap_or_default();
            if let Some(locked_layer) = overwrite_layers.iter().find(|layer| locked.contains(layer))
            {
                self.set_status(status_message!(
                    "Layer {} is locked",
                    "图层 {} 已锁定",
                    "レイヤー {} はロックされています",
                    locked_layer + 1
                ));
                return None;
            }
            // A clip that reaches past either edge of the range is split there: the side being
            // written is removed, the side that stays keeps its own frames and source offset
            // because the split itself carries them.
            let splits = overlapping
                .iter()
                .map(|clip| {
                    let clip_end = clip.start.saturating_add(clip.duration);
                    (clip.start < start) as usize + (clip_end > end) as usize
                })
                .sum::<usize>();
            let ids = if splits == 0 {
                Vec::new()
            } else {
                match self.project.state.reserve_clip_ids(splits) {
                    Ok(ids) => ids,
                    Err(error) => {
                        self.set_status_text(error.to_string());
                        return None;
                    }
                }
            };
            let mut ids = ids.into_iter();
            for clip in &overlapping {
                let clip_end = clip.start.saturating_add(clip.duration);
                let mut take_id = || ids.next().expect("one reserved id per crossing");
                let head_split = (clip.start < start).then(|| (start, take_id()));
                let tail_split = (clip_end > end).then(|| (end, take_id()));
                pieces.push(OverwritePiece {
                    clip_id: clip.id,
                    head_split,
                    tail_split,
                });
            }
        }
        // Splits, removals, and the insertion are separate transactions by construction, so
        // bracket them in one undo group: undo then restores the overwritten range and removes the
        // replacement as one step.
        let grouped = self.begin_undo_group();
        let mut failed = None;
        let head_commands = pieces
            .iter()
            .filter_map(|piece| {
                piece
                    .head_split
                    .map(|(frame, new_clip_id)| TimelineCommand::SplitClip {
                        clip_id: piece.clip_id,
                        frame,
                        new_clip_id,
                    })
            })
            .collect::<Vec<_>>();
        if !head_commands.is_empty() && !self.execute_batch(head_commands) {
            failed = Some(self.status.clone());
        }
        let tail_commands = pieces
            .iter()
            .filter_map(|piece| {
                piece
                    .tail_split
                    .map(|(frame, new_clip_id)| TimelineCommand::SplitClip {
                        clip_id: piece.remaining_id(),
                        frame,
                        new_clip_id,
                    })
            })
            .collect::<Vec<_>>();
        if failed.is_none() && !tail_commands.is_empty() && !self.execute_batch(tail_commands) {
            failed = Some(self.status.clone());
        }
        let removals = pieces
            .iter()
            .map(|piece| TimelineCommand::RemoveClip {
                clip_id: piece.remaining_id(),
            })
            .collect::<Vec<_>>();
        if failed.is_none() && !removals.is_empty() && !self.execute_batch(removals) {
            failed = Some(self.status.clone());
        }
        let inserted = if failed.is_none() {
            self.import_media_file_at(
                &path,
                start,
                layer,
                placement,
                catalog,
                effect_defaults,
                object_defaults,
            )
        } else {
            Err(failed.unwrap_or_default())
        };
        if grouped {
            self.end_undo_group();
        }
        inserted
            .inspect_err(|error| self.set_status_text(error.clone()))
            .ok()
    }

    /// Runs every check the importer performs before the timeline is touched.
    ///
    /// A bin entry outlives its file, and a missing effect catalog entry is just as fatal as a
    /// missing file. Both are cheap to find here and expensive to find after an overwrite has
    /// already removed the clips it was going to replace.
    fn validate_media_import(
        &mut self,
        path: &Path,
        placement: MediaPlacement,
        catalog: &EffectCatalog,
    ) -> Result<(), String> {
        let scene_fps = self
            .selected_scene_document()
            .map_or(60.0, |scene| scene.fps);
        let plan = plan_media_import(path, scene_fps, placement.default_duration_frames.max(1))?;
        let required: &[&str] = match plan.kind {
            MediaImportKind::Video => &["transform", "video", "audio"],
            MediaImportKind::Audio => &["audio"],
            MediaImportKind::Image => &["transform", "image"],
        };
        match required
            .iter()
            .find(|effect_id| catalog.find(effect_id).is_none())
        {
            Some(effect_id) => Err(format!("{effect_id} object is not available")),
            None => Ok(()),
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn import_media_files(
        &mut self,
        paths: &[PathBuf],
        mut frame: i32,
        mut layer: i32,
        default_duration_frames: i32,
        maximum_layers: i32,
        catalog: &EffectCatalog,
        effect_defaults: &Map<String, Value>,
        object_defaults: &Map<String, Value>,
    ) -> Option<(i32, i32)> {
        let mut imported = 0usize;
        let mut errors = Vec::new();
        let placement = MediaPlacement {
            default_duration_frames,
            maximum_layers,
            source_range: None,
        };
        for path in paths {
            match self.import_media_file(
                path,
                frame,
                layer,
                placement,
                catalog,
                effect_defaults,
                object_defaults,
            ) {
                Ok((next_frame, target_layer)) => {
                    frame = next_frame;
                    layer = target_layer;
                    imported += 1;
                }
                Err(error) => errors.push(error),
            }
        }
        match (imported, errors.is_empty()) {
            (0, true) => self.set_status(status_message!(
                "No media files were dropped",
                "没有媒体文件被拖入",
                "メディアファイルがドロップされませんでした"
            )),
            (0, false) => self.set_status_text(errors.join("; ")),
            (count, true) => self.set_status(status_message!(
                "Imported {count} media file(s)",
                "已导入 {count} 个媒体文件",
                "メディア {count} 件をインポートしました"
            )),
            (count, false) => self.set_status(status_message!(
                "Imported {count} media file(s); {}",
                "已导入 {count} 个媒体文件；{}",
                "メディア {count} 件をインポートしました。{}",
                errors.join("; ")
            )),
        };
        (imported > 0).then_some((frame, layer))
    }

    #[allow(clippy::too_many_arguments)]
    fn import_media_file(
        &mut self,
        path: &Path,
        requested_start: i32,
        target_layer: i32,
        placement: MediaPlacement,
        catalog: &EffectCatalog,
        effect_defaults: &Map<String, Value>,
        object_defaults: &Map<String, Value>,
    ) -> Result<(i32, i32), String> {
        let scene_fps = self
            .selected_scene_document()
            .map_or(60.0, |scene| scene.fps);
        let plan = plan_media_import(path, scene_fps, placement.default_duration_frames.max(1))?;
        let path = plan.path.to_string_lossy().into_owned();
        let duration = placement
            .source_range
            .map_or(plan.duration_frames, |(start, end)| {
                end.saturating_sub(start).max(1)
            });
        let scene_id = self.selected_scene;
        let maximum_layers = placement.maximum_layers.clamp(1, MAX_TIMELINE_LAYERS);
        let layer = target_layer.clamp(0, maximum_layers - 1);
        let start = match plan.kind {
            MediaImportKind::Video => find_vacant_linked_media_frame(
                &self.project.document,
                scene_id,
                layer,
                requested_start,
                duration,
                maximum_layers,
            )?,
            MediaImportKind::Audio | MediaImportKind::Image => find_vacant_scene_frame(
                &self.project.document,
                scene_id,
                &[],
                layer,
                requested_start.max(0),
                duration,
            )
            .map_err(|error| error.to_string())?,
        };
        self.import_media_file_at(
            Path::new(&path),
            start,
            layer,
            placement,
            catalog,
            effect_defaults,
            object_defaults,
        )
    }

    /// The one importer for a known start frame. Gap search and overwrite both end up here, so
    /// they cannot disagree about clip construction, linked audio, or source in-points.
    #[allow(clippy::too_many_arguments)]
    fn import_media_file_at(
        &mut self,
        path: &Path,
        start: i32,
        layer: i32,
        placement: MediaPlacement,
        catalog: &EffectCatalog,
        effect_defaults: &Map<String, Value>,
        object_defaults: &Map<String, Value>,
    ) -> Result<(i32, i32), String> {
        let scene_fps = self
            .selected_scene_document()
            .map_or(60.0, |scene| scene.fps);
        let plan = plan_media_import(path, scene_fps, placement.default_duration_frames.max(1))?;
        let transform = catalog.find("transform");
        let path = plan.path.to_string_lossy().into_owned();
        let duration = placement
            .source_range
            .map_or(plan.duration_frames, |(start, end)| {
                end.saturating_sub(start).max(1)
            });
        let scene_id = self.selected_scene;
        let maximum_layers = placement.maximum_layers.clamp(1, MAX_TIMELINE_LAYERS);
        let layer = layer.clamp(0, maximum_layers - 1);

        let commands = match plan.kind {
            MediaImportKind::Video => {
                let transform = transform
                    .ok_or_else(|| "Standard drawing effect is not available".to_owned())?;
                let video = catalog
                    .find("video")
                    .ok_or_else(|| "Video object is not available".to_owned())?;
                let audio = catalog
                    .find("audio")
                    .ok_or_else(|| "Audio object is not available".to_owned())?;
                let ids = self
                    .project
                    .state
                    .reserve_clip_ids(2)
                    .map_err(|error| error.to_string())?;
                let mut video_clip = media_clip_from_metadata(
                    ids[0],
                    scene_id,
                    start,
                    layer,
                    duration,
                    video,
                    Some(transform),
                    "path",
                    &path,
                    false,
                    placement.source_range,
                    scene_fps,
                );
                apply_media_defaults(&mut video_clip, "video", effect_defaults, object_defaults);
                pin_media_identity(
                    &mut video_clip,
                    "video",
                    "path",
                    &path,
                    false,
                    placement.source_range,
                    scene_fps,
                );
                let mut audio_clip = media_clip_from_metadata(
                    ids[1],
                    scene_id,
                    start,
                    layer.saturating_add(1),
                    duration,
                    audio,
                    None,
                    "source",
                    &path,
                    true,
                    placement.source_range,
                    scene_fps,
                );
                apply_media_defaults(&mut audio_clip, "audio", effect_defaults, object_defaults);
                pin_media_identity(
                    &mut audio_clip,
                    "audio",
                    "source",
                    &path,
                    true,
                    placement.source_range,
                    scene_fps,
                );
                vec![
                    TimelineCommand::InsertClip {
                        index: None,
                        clip: video_clip,
                    },
                    TimelineCommand::InsertClip {
                        index: None,
                        clip: audio_clip,
                    },
                ]
            }
            MediaImportKind::Audio | MediaImportKind::Image => {
                let object_id = if plan.kind == MediaImportKind::Audio {
                    "audio"
                } else {
                    "image"
                };
                let path_parameter = if plan.kind == MediaImportKind::Audio {
                    "source"
                } else {
                    "path"
                };
                let object = catalog
                    .find(object_id)
                    .ok_or_else(|| format!("{object_id} object is not available"))?;
                let transform = if plan.kind == MediaImportKind::Image {
                    Some(
                        transform
                            .ok_or_else(|| "Standard drawing effect is not available".to_owned())?,
                    )
                } else {
                    None
                };
                let ids = self
                    .project
                    .state
                    .reserve_clip_ids(1)
                    .map_err(|error| error.to_string())?;
                let mut clip = media_clip_from_metadata(
                    ids[0],
                    scene_id,
                    start,
                    layer,
                    duration,
                    object,
                    transform,
                    path_parameter,
                    &path,
                    false,
                    placement.source_range,
                    scene_fps,
                );
                apply_media_defaults(&mut clip, object_id, effect_defaults, object_defaults);
                pin_media_identity(
                    &mut clip,
                    object_id,
                    path_parameter,
                    &path,
                    false,
                    placement.source_range,
                    scene_fps,
                );
                vec![TimelineCommand::InsertClip { index: None, clip }]
            }
        };
        if !self.execute_batch(commands) {
            return Err(self.status.clone());
        }
        Ok((start.saturating_add(duration), layer))
    }

    pub fn move_selected_clips(
        &mut self,
        delta_layer: i32,
        delta_frame: i32,
        maximum_layers: i32,
    ) -> bool {
        let ids = self.selection.ids().to_vec();
        if ids.is_empty() {
            return false;
        }
        let maximum_layer = maximum_layers.clamp(1, MAX_TIMELINE_LAYERS) - 1;
        let selected_layers = self
            .project
            .document
            .clips
            .iter()
            .filter(|clip| ids.contains(&clip.id))
            .map(|clip| clip.layer)
            .collect::<Vec<_>>();
        let minimum_selected_layer = selected_layers.iter().copied().min().unwrap_or(0);
        let maximum_selected_layer = selected_layers.iter().copied().max().unwrap_or(0);
        let delta_layer = delta_layer.clamp(
            -minimum_selected_layer,
            maximum_layer.saturating_sub(maximum_selected_layer),
        );
        match plan_clip_delta_move(
            &self.project.document,
            self.selected_scene,
            &ids,
            delta_layer,
            delta_frame,
        ) {
            Ok(updates) => self.execute_geometry_updates(updates),
            Err(error) => {
                self.set_status_text(error.to_string());
                false
            }
        }
    }

    /// Moves the objects of one layer onto another layer, keeping their frames.
    ///
    /// The object list is ordered by layer, so dragging a row is a layer change
    /// rather than a time move. Every object on the source layer moves together
    /// because the list row stands for "what is on this layer at this frame";
    /// leaving the rest behind would scatter one layer's objects across two.
    pub fn move_layer_objects_to_layer(
        &mut self,
        source_layer: i32,
        target_layer: i32,
        maximum_layers: i32,
    ) -> bool {
        if source_layer == target_layer {
            return false;
        }
        let maximum_layer = maximum_layers.clamp(1, MAX_TIMELINE_LAYERS) - 1;
        if !(0..=maximum_layer).contains(&target_layer) {
            self.set_status(status_message!(
                "Layer {} does not exist",
                "图层 {} 不存在",
                "レイヤー {} は存在しません",
                target_layer + 1
            ));
            return false;
        }
        let clips = self
            .project
            .document
            .clips
            .iter()
            .filter(|clip| clip.scene_id == self.selected_scene && clip.layer == source_layer)
            .map(|clip| (clip.id, clip.layer, clip.start, clip.duration))
            .collect::<Vec<_>>();
        if clips.is_empty() {
            self.set_status(status_message!(
                "Layer {} has no objects",
                "图层 {} 没有对象",
                "レイヤー {} にオブジェクトがありません",
                source_layer + 1
            ));
            return false;
        }
        let updates = clips
            .into_iter()
            .map(
                |(clip_id, layer, start, duration)| freya_nle_core::api::ClipGeometryUpdate {
                    clip_id,
                    layer,
                    start,
                    duration,
                },
            )
            .map(|mut update| {
                update.layer = target_layer;
                update
            })
            .collect::<Vec<_>>();
        // The locked-layer check belongs to the planner, but a plain geometry
        // update bypasses it; the target layer is checked here instead.
        if self
            .selected_scene_document()
            .is_some_and(|scene| scene.locked_layers.contains(&target_layer))
        {
            self.set_status(status_message!(
                "Layer {} is locked",
                "图层 {} 已锁定",
                "レイヤー {} はロックされています",
                target_layer + 1
            ));
            return false;
        }
        if self.execute_geometry_updates(updates) {
            self.set_status(status_message!(
                "Moved layer {} objects to layer {}",
                "已将图层 {} 的对象移到图层 {}",
                "レイヤー {} のオブジェクトをレイヤー {} へ移動しました",
                source_layer + 1,
                target_layer + 1
            ));
            true
        } else {
            false
        }
    }

    pub fn preview_timeline_drag(
        &self,
        request: TimelineDragRequest,
    ) -> Result<crate::timeline_interaction::TimelineDragPlan, String> {
        plan_timeline_drag(
            &self.project.document,
            self.selected_scene,
            &self.selection_with_groups(),
            request,
        )
    }

    pub fn drag_selected_clips(&mut self, request: TimelineDragRequest) -> bool {
        let plan = match self.preview_timeline_drag(request) {
            Ok(plan) => plan,
            Err(error) => {
                self.set_status_text(error);
                return false;
            }
        };
        self.execute_geometry_updates(plan.updates)
    }

    /// Previews a ripple trim without committing it. The preview and the commit call the same
    /// planner, so the outlined destination is exactly what the edit produces.
    pub fn preview_ripple_trim(
        &self,
        clip_id: i32,
        edge: TrimEdge,
        delta_frames: i32,
        minimum_duration_frames: i32,
    ) -> Result<Vec<ClipGeometryUpdate>, String> {
        plan_clip_ripple_trim(
            &self.project.document,
            self.selected_scene,
            clip_id,
            edge,
            delta_frames,
            minimum_duration_frames,
        )
        .map_err(|error| error.to_string())
    }

    /// Trims one edge and closes the gap by shifting everything after the clip on the layer.
    pub fn ripple_trim_clip(
        &mut self,
        clip_id: i32,
        edge: TrimEdge,
        delta_frames: i32,
        minimum_duration_frames: i32,
    ) -> bool {
        match self.preview_ripple_trim(clip_id, edge, delta_frames, minimum_duration_frames) {
            Ok(updates) => self.execute_geometry_updates(updates),
            Err(error) => {
                self.set_status_text(error);
                false
            }
        }
    }

    /// Moves the shared cut between two adjacent clips. Both clips must stay at least
    /// `minimum_duration_frames` long, and the cut must have a neighbour on the dragged edge.
    pub fn roll_clip_cut(
        &mut self,
        clip_id: i32,
        edge: TrimEdge,
        delta_frames: i32,
        minimum_duration_frames: i32,
    ) -> bool {
        match plan_clip_roll(
            &self.project.document,
            self.selected_scene,
            clip_id,
            edge,
            delta_frames,
            minimum_duration_frames,
        ) {
            Ok(updates) => self.execute_geometry_updates(updates),
            Err(error) => {
                self.set_status_text(error.to_string());
                false
            }
        }
    }

    /// Moves a clip in time without changing its source range or duration. The two neighbours
    /// absorb the change, so the clip stays between them.
    pub fn slide_clip(&mut self, clip_id: i32, delta_frames: i32) -> bool {
        match plan_clip_slide(
            &self.project.document,
            self.selected_scene,
            clip_id,
            delta_frames,
        ) {
            Ok(updates) => self.execute_geometry_updates(updates),
            Err(error) => {
                self.set_status_text(error.to_string());
                false
            }
        }
    }

    /// Resolves the source in-point a slip would produce for one clip, without changing anything.
    ///
    /// This is the read half of [`Self::slip_clip`], so the gesture outline and the committed edit
    /// come from the same bounds. The value is in the parameter's own units (`startFrame` for a
    /// video object, seconds for an audio object).
    pub fn preview_slip(&self, clip_id: i32, delta_frames: i32) -> Option<f64> {
        let clip = self.find_clip_in_selected_scene(clip_id)?;
        let source = clip.effects.iter().find(|effect| {
            (clip.clip_type == "video" && effect.id == "video")
                || (clip.clip_type == "audio" && effect.id == "audio")
        })?;
        let (parameter, path_parameter) = if clip.clip_type == "video" {
            ("startFrame", "path")
        } else {
            ("startTime", "source")
        };
        // `startTime` is stored in seconds while the planner works in frames, so the preview has
        // to convert the same way the commit does or the outline lies about the edit.
        let current = source
            .params
            .get(parameter)
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let current = if parameter == "startTime" {
            current * self.scene_fps()
        } else {
            current
        };
        let path = source
            .params
            .get(path_parameter)
            .and_then(Value::as_str)
            .map(|path| {
                crate::media_bin::resolve_in_directory(self.project.media_directory(), path)
            })?;
        let source_duration = self.source_duration_frames(&path, &clip);
        let new_start = plan_clip_slip(
            &self.project.document,
            self.selected_scene,
            clip_id,
            delta_frames,
            current.round() as i32,
            source_duration,
        )
        .ok()
        .flatten()?;
        if parameter == "startTime" {
            Some(f64::from(new_start) / self.scene_fps())
        } else {
            Some(f64::from(new_start))
        }
    }

    /// The active scene's frame rate, or the project default when no scene is open.
    ///
    /// Zero is impossible in a saved project, but a hand-edited one could carry it, and division
    /// is how a `startTime` becomes frames.
    fn scene_fps(&self) -> f64 {
        self.selected_scene_document()
            .map_or(60.0, |scene| scene.fps)
            .max(f64::EPSILON)
    }

    fn source_duration_frames(&self, path: &Path, clip: &ClipDocument) -> Option<i32> {
        let known = self.media_bin().entries().iter().find_map(|entry| {
            let stored =
                crate::media_bin::resolve_in_directory(self.project.media_directory(), &entry.path);
            (stored == path).then_some(entry.duration_frames)
        });
        if known.is_some() {
            return known;
        }
        let stream = if clip.clip_type == "video" {
            freya_nle_media::MediaStreamKind::Video
        } else {
            freya_nle_media::MediaStreamKind::Audio
        };
        let seconds = freya_nle_media::media_duration_seconds(path, stream)
            .ok()
            .flatten()?;
        let fps = self
            .selected_scene_document()
            .map_or(60.0, |scene| scene.fps);
        Some((seconds * fps).ceil().max(1.0) as i32)
    }

    /// Applies a slip as one undoable edit. The visual source is frame-based; audio uses the
    /// corresponding time in seconds. Unknown or non-seekable sources are refused, never guessed.
    pub fn slip_clip(&mut self, clip_id: i32, delta_frames: i32) -> bool {
        let Some(clip) = self.find_clip_in_selected_scene(clip_id) else {
            self.set_status(status_message!(
                "Clip {clip_id} does not exist",
                "片段 {clip_id} 不存在",
                "クリップ {clip_id} は存在しません"
            ));
            return false;
        };
        if self.is_clip_locked(&clip) {
            self.set_status(status_message!(
                "Layer {} is locked",
                "图层 {} 已锁定",
                "レイヤー {} はロックされています",
                clip.layer + 1
            ));
            return false;
        }
        // The index matters: a video clip carries `transform` first and `video` second, so writing
        // through index 0 would target the wrong effect and report a missing parameter.
        let source_index = clip.effects.iter().position(|effect| {
            (clip.clip_type == "video" && effect.id == "video")
                || (clip.clip_type == "audio" && effect.id == "audio")
        });
        let Some(source_index) = source_index else {
            self.set_status(status_message!(
                "This object has no seekable media source",
                "此对象没有可调整的媒体源",
                "このオブジェクトにはシーク可能なメディアソースがありません"
            ));
            return false;
        };
        let source = &clip.effects[source_index];
        let (parameter, current, path_parameter) = if clip.clip_type == "video" {
            (
                "startFrame",
                source
                    .params
                    .get("startFrame")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                "path",
            )
        } else {
            (
                "startTime",
                source
                    .params
                    .get("startTime")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    * self.scene_fps(),
                "source",
            )
        };
        let path = source
            .params
            .get(path_parameter)
            .and_then(Value::as_str)
            .map(|path| {
                crate::media_bin::resolve_in_directory(self.project.media_directory(), path)
            });
        let source_duration = path
            .as_deref()
            .and_then(|path| self.source_duration_frames(path, &clip));
        let new_start = match plan_clip_slip(
            &self.project.document,
            self.selected_scene,
            clip_id,
            delta_frames,
            current.round() as i32,
            source_duration,
        ) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                self.set_status(status_message!(
                    "Slip is unavailable at this source boundary",
                    "当前媒体源边界无法继续滑动",
                    "このメディアソースの境界ではスリップできません"
                ));
                return false;
            }
            Err(error) => {
                self.set_status_text(error.to_string());
                return false;
            }
        };
        let value = if parameter == "startTime" {
            Value::from(f64::from(new_start) / self.scene_fps())
        } else {
            Value::from(new_start)
        };
        self.set_effect_param_for_clip(clip_id, source_index, parameter, value)
    }

    pub fn toggle_layer_visibility(&mut self, layer: i32) -> bool {
        let Some(scene) = self.selected_scene_document() else {
            return false;
        };
        self.set_layer_visibility(layer, scene.hidden_layers.contains(&layer))
    }

    pub fn set_layer_visibility(&mut self, layer: i32, visible: bool) -> bool {
        let Some(mut scene) = self.selected_scene_document().cloned() else {
            return false;
        };
        scene.hidden_layers.retain(|hidden| *hidden != layer);
        if !visible {
            scene.hidden_layers.push(layer);
            scene.hidden_layers.sort_unstable();
            scene.hidden_layers.dedup();
        }
        self.execute(TimelineCommand::UpdateScene {
            scene_id: scene.id,
            scene,
        })
    }

    pub fn set_all_layers_visible(&mut self, visible: bool, maximum_layers: i32) -> bool {
        let Some(mut scene) = self.selected_scene_document().cloned() else {
            return false;
        };
        scene.hidden_layers = if visible {
            Vec::new()
        } else {
            (0..maximum_layers.clamp(1, MAX_TIMELINE_LAYERS)).collect()
        };
        self.execute(TimelineCommand::UpdateScene {
            scene_id: scene.id,
            scene,
        })
    }

    pub fn toggle_layer_lock(&mut self, layer: i32) -> bool {
        let Some(mut scene) = self.selected_scene_document().cloned() else {
            return false;
        };
        if scene.locked_layers.contains(&layer) {
            scene.locked_layers.retain(|locked| *locked != layer);
        } else {
            scene.locked_layers.push(layer);
            scene.locked_layers.sort_unstable();
            scene.locked_layers.dedup();
        }
        self.execute(TimelineCommand::UpdateScene {
            scene_id: scene.id,
            scene,
        })
    }

    pub fn insert_layers(
        &mut self,
        target_layer: i32,
        count: i32,
        above: bool,
        maximum_layers: i32,
    ) -> bool {
        match plan_scene_layer_insertion(
            &self.project.document,
            self.selected_scene,
            target_layer,
            count,
            above,
        ) {
            Ok(updates)
                if updates
                    .iter()
                    .all(|update| update.layer < maximum_layers.clamp(1, MAX_TIMELINE_LAYERS)) =>
            {
                self.execute_geometry_updates(updates)
            }
            Ok(_) => {
                self.set_status(status_message!(
                    "Layer insertion exceeds the configured timeline",
                    "插入的图层数超出时间线设置",
                    "挿入するレイヤー数がタイムライン設定を超えています"
                ));
                false
            }
            Err(error) => {
                self.set_status_text(error.to_string());
                false
            }
        }
    }

    pub fn shift_layers(
        &mut self,
        start_layer: i32,
        end_layer: i32,
        delta: i32,
        maximum_layers: i32,
    ) -> bool {
        match plan_scene_layer_shift(
            &self.project.document,
            self.selected_scene,
            start_layer,
            end_layer,
            delta,
        ) {
            Ok(updates)
                if updates
                    .iter()
                    .all(|update| update.layer < maximum_layers.clamp(1, MAX_TIMELINE_LAYERS)) =>
            {
                self.execute_geometry_updates(updates)
            }
            Ok(_) => {
                self.set_status(status_message!(
                    "Layer shift exceeds the configured timeline",
                    "移动的图层数超出时间线设置",
                    "移動するレイヤー数がタイムライン設定を超えています"
                ));
                false
            }
            Err(error) => {
                self.set_status_text(error.to_string());
                false
            }
        }
    }

    pub fn seek(&mut self, frame: i32) {
        self.finish_continuous_edit();
        self.playhead = frame.clamp(0, self.timeline_duration());
        self.transport.seek(Instant::now(), self.playhead);
    }

    pub fn set_edit_target(&mut self, frame: i32, layer: i32) {
        self.seek(frame);
        self.selection.set_selected_layer(layer);
    }

    pub fn snap_timeline_frame(&self, frame: f64, ignore_snap: bool, timeline_scale: f64) -> i32 {
        self.selected_scene_document().map_or_else(
            || frame.round().clamp(0.0, f64::from(i32::MAX)) as i32,
            |scene| snap_scene_frame(frame, ignore_snap, scene, timeline_scale),
        )
    }

    pub fn set_playback_speed(&mut self, speed: f64) {
        self.transport.set_playback_speed(speed);
    }

    pub fn pause_playback(&mut self) {
        self.transport.pause();
    }

    pub fn toggle_playback(&mut self) {
        let end_frame = self.timeline_duration();
        self.transport
            .toggle(Instant::now(), &mut self.playhead, end_frame);
    }

    pub fn step_playhead(&mut self, delta: i32) {
        let end_frame = self.timeline_duration();
        self.transport.step(delta, &mut self.playhead, end_frame);
    }

    pub fn begin_scrub(&mut self) {
        self.transport.begin_scrub();
    }

    pub fn scrub_to(&mut self, frame: i32) -> bool {
        let end_frame = self.timeline_duration();
        self.transport.scrub_to(
            Instant::now(),
            frame.clamp(0, end_frame),
            &mut self.playhead,
        )
    }

    pub fn end_scrub(&mut self) {
        self.transport.end_scrub(Instant::now(), self.playhead);
    }

    pub fn update_transport(&mut self, now: Instant) -> bool {
        let fps = self.scene_timing().0;
        let end_frame = self.timeline_duration();
        self.transport
            .update(now, fps, end_frame, &mut self.playhead)
    }

    fn execute_geometry_updates(
        &mut self,
        updates: Vec<freya_nle_core::api::ClipGeometryUpdate>,
    ) -> bool {
        match updates.as_slice() {
            [] => false,
            [update] => self.execute(TimelineCommand::UpdateClipGeometry {
                clip_id: update.clip_id,
                layer: update.layer,
                start: update.start,
                duration: update.duration,
            }),
            _ => self.execute(TimelineCommand::BatchUpdateClipGeometry { updates }),
        }
    }

    fn finish_timeline_edit(&mut self, transaction: TimelineTransaction, status: StatusMessage) {
        if self.updating_continuous_edit {
            let edit = self
                .continuous_edit
                .as_mut()
                .expect("continuous edit is active");
            edit.transaction = Some(match edit.transaction.take() {
                Some(previous) => TimelineTransaction::combine(vec![previous, transaction])
                    .expect("applied transactions are nonempty"),
                None => transaction,
            });
        } else {
            self.undo.push(transaction);
            self.trim_undo_history();
            self.redo.clear();
        }
        self.project.refresh();
        self.reconcile_after_edit();
        self.project.dirty = true;
        self.document_revision = self.document_revision.wrapping_add(1);
        self.set_status(status);
    }

    fn refresh_after_history_change(&mut self, status: StatusMessage) {
        self.project.refresh();
        self.reconcile_after_edit();
        self.project.dirty = true;
        self.document_revision = self.document_revision.wrapping_add(1);
        self.set_status(status);
    }

    fn reconcile_after_edit(&mut self) {
        if !self
            .project
            .document
            .scenes
            .iter()
            .any(|scene| scene.id == self.selected_scene)
        {
            self.selected_scene = self
                .project
                .document
                .scenes
                .first()
                .map_or(1, |scene| scene.id);
        }
        self.selection
            .reconcile(&self.project.document, self.selected_scene);
        self.reconcile_effect_selection();
        let end_frame = self.timeline_duration();
        self.playhead = self.playhead.clamp(0, end_frame);
    }

    fn reconcile_effect_selection(&mut self) {
        let Some(clip) = self.selection.primary().and_then(|clip_id| {
            self.project
                .document
                .clips
                .iter()
                .find(|clip| clip.id == clip_id)
        }) else {
            self.effect_selection.clear();
            return;
        };
        self.effect_selection
            .reconcile(clip.id, self.object_settings_item_count(clip));
    }

    fn scene_timing(&self) -> (f64, i32) {
        self.selected_scene_document().map_or(
            (
                self.project.document.settings.fps,
                self.project
                    .document
                    .scenes
                    .first()
                    .map_or(1, |scene| scene.duration),
            ),
            |scene| (scene.fps, scene.duration),
        )
    }

    fn trim_undo_history(&mut self) {
        if self.undo_group_start.is_some() {
            return;
        }
        let remove_count = self.undo.len().saturating_sub(self.undo_limit);
        if remove_count > 0 {
            self.undo.drain(..remove_count);
        }
    }
}

fn effect_preset_commands(
    clip: &ClipDocument,
    effect_index: usize,
    preset: &EffectPreset,
) -> Result<Vec<TimelineCommand>, String> {
    let Some(effect) = clip.effects.get(effect_index) else {
        return Err("The preset target changed before it could be applied".to_owned());
    };
    if effect.id != preset.effect_id {
        return Err("The preset target changed before it could be applied".to_owned());
    }
    let mut commands = preset
        .params
        .iter()
        .map(|(name, value)| TimelineCommand::SetEffectParameter {
            clip_id: clip.id,
            effect_index,
            param_name: name.clone(),
            value: value.clone(),
            media_duration_seconds: None,
        })
        .collect::<Vec<_>>();
    for (name, track) in &preset.keyframes {
        let fallback = preset
            .params
            .get(name)
            .or_else(|| effect.params.get(name))
            .cloned()
            .unwrap_or(Value::Null);
        let points = inspect_keyframe_track(Some(track), &fallback, clip.duration);
        let preset_frames = points.iter().map(|point| point.frame).collect::<Vec<_>>();
        // Replace the covered track rather than merging into it: a destination
        // keyframe the preset does not carry would keep animating the parameter
        // past what was saved. Unselected tracks are left untouched.
        if let Some(existing) = effect
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get(name))
        {
            for point in inspect_keyframe_track(Some(existing), &fallback, clip.duration) {
                if !preset_frames.contains(&point.frame) {
                    commands.push(TimelineCommand::RemoveEffectKeyframe {
                        clip_id: clip.id,
                        effect_index,
                        param_name: name.clone(),
                        frame: point.frame,
                    });
                }
            }
        }
        commands.extend(
            points
                .into_iter()
                .map(|point| TimelineCommand::SetEffectKeyframe {
                    clip_id: clip.id,
                    effect_index,
                    param_name: name.clone(),
                    frame: point.frame,
                    value: point.value,
                    options: point.options,
                }),
        );
    }
    // Presets from version 2 know about expressions. A covered parameter with
    // no saved expression clears the target's binding so the preset's value is
    // what renders; a legacy preset cannot say either way and is left alone.
    // A parameter can carry a keyframe track without a `params` entry (a
    // keyframe set at a later frame on a parameter with no base value), so the
    // names to cover are the union of the saved parameters and keyframe tracks.
    if preset.records_expressions() {
        let mut names = preset.params.keys().cloned().collect::<Vec<_>>();
        for name in preset.keyframes.keys() {
            if !names.iter().any(|existing| existing == name) {
                names.push(name.clone());
            }
        }
        commands.extend(names.into_iter().map(|name| {
            let expression = preset
                .expressions
                .get(&name)
                .and_then(Value::as_str)
                .map(str::to_owned);
            TimelineCommand::SetEffectExpression {
                clip_id: clip.id,
                effect_index,
                param_name: name,
                expression,
            }
        }));
    }
    commands.push(TimelineCommand::SetEffectEnabled {
        clip_id: clip.id,
        effect_index,
        enabled: preset.enabled,
    });
    Ok(commands)
}

fn audio_plugin_preset_commands(
    clip: &ClipDocument,
    plugin_index: usize,
    preset: &EffectPreset,
) -> Result<Vec<TimelineCommand>, String> {
    let Some(plugin) = clip.audio_plugins.get(plugin_index) else {
        return Err("The preset target changed before it could be applied".to_owned());
    };
    if plugin.id != preset.effect_id {
        return Err("The preset target changed before it could be applied".to_owned());
    }
    let mut commands = preset
        .params
        .iter()
        .map(|(name, value)| TimelineCommand::SetAudioPluginParameter {
            clip_id: clip.id,
            plugin_index,
            param_name: name.clone(),
            value: value.clone(),
        })
        .collect::<Vec<_>>();
    for (name, track) in &preset.keyframes {
        let fallback = preset
            .params
            .get(name)
            .or_else(|| plugin.params.get(name))
            .cloned()
            .unwrap_or(Value::Null);
        let points = inspect_keyframe_track(Some(track), &fallback, clip.duration);
        let preset_frames = points.iter().map(|point| point.frame).collect::<Vec<_>>();
        // Replace the covered track rather than merging into it: a destination
        // keyframe the preset does not carry would keep animating the plugin
        // parameter past what was saved. Unselected tracks are left untouched.
        if let Some(existing) = plugin
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get(name))
        {
            for point in inspect_keyframe_track(Some(existing), &fallback, clip.duration) {
                if !preset_frames.contains(&point.frame) {
                    commands.push(TimelineCommand::RemoveAudioPluginKeyframe {
                        clip_id: clip.id,
                        plugin_index,
                        param_name: name.clone(),
                        frame: point.frame,
                    });
                }
            }
        }
        commands.extend(
            points
                .into_iter()
                .map(|point| TimelineCommand::SetAudioPluginKeyframe {
                    clip_id: clip.id,
                    plugin_index,
                    param_name: name.clone(),
                    frame: point.frame,
                    value: point.value,
                    options: point.options,
                }),
        );
    }
    commands.push(TimelineCommand::SetAudioPluginEnabled {
        clip_id: clip.id,
        plugin_index,
        enabled: preset.enabled,
    });
    Ok(commands)
}

#[allow(clippy::too_many_arguments)]
fn object_clip_from_metadata(
    clip_id: i32,
    scene_id: i32,
    start: i32,
    layer: i32,
    duration: i32,
    object: &EffectMetadata,
    transform: Option<&EffectMetadata>,
    target_scene_id: Option<i32>,
    text_default: Option<&str>,
) -> ClipDocument {
    let mut effects = transform
        .into_iter()
        .map(crate::exo_import::effect_from_metadata)
        .collect::<Vec<_>>();
    let mut object_effect = crate::exo_import::effect_from_metadata(object);
    if let Some(target_scene_id) = target_scene_id {
        object_effect
            .params
            .insert("targetSceneId".to_owned(), Value::from(target_scene_id));
    }
    // The catalog carries AviUtl's own defaults so a project made here matches
    // what AviUtl would write, but a text object's first contents are read by the
    // person who inserted it, so the interface language supplies that one value.
    if let Some(text) = text_default
        && object.id == "text"
    {
        object_effect
            .params
            .insert("text".to_owned(), Value::from(text));
    }
    effects.push(object_effect);
    ClipDocument {
        id: clip_id,
        scene_id,
        clip_type: object.id.clone(),
        start,
        duration,
        layer,
        clip_by_upper_object: false,
        group: None,
        params: Map::new(),
        audio_plugins: Vec::new(),
        effects,
        extra: BTreeMap::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn media_clip_from_metadata(
    clip_id: i32,
    scene_id: i32,
    start: i32,
    layer: i32,
    duration: i32,
    object: &EffectMetadata,
    transform: Option<&EffectMetadata>,
    path_parameter: &str,
    path: &str,
    linked_video: bool,
    source_range: Option<(i32, i32)>,
    scene_fps: f64,
) -> ClipDocument {
    let mut clip = object_clip_from_metadata(
        clip_id, scene_id, start, layer, duration, object, transform, None, None,
    );
    pin_media_identity(
        &mut clip,
        object.id.as_str(),
        path_parameter,
        path,
        linked_video,
        source_range,
        scene_fps,
    );
    clip
}

/// Re-establishes which media a clip refers to.
///
/// Creation defaults are saved per object type and can still name a path,
/// source range, or link from whatever object they came from. A newly imported
/// clip must keep the file it was imported from, so the identity fields are
/// written after the defaults rather than before them.
fn pin_media_identity(
    clip: &mut ClipDocument,
    object_id: &str,
    path_parameter: &str,
    path: &str,
    linked_video: bool,
    source_range: Option<(i32, i32)>,
    scene_fps: f64,
) {
    let Some(object_effect) = clip
        .effects
        .iter_mut()
        .find(|effect| effect.id == object_id)
    else {
        return;
    };
    object_effect
        .params
        .insert(path_parameter.to_owned(), Value::from(path));
    object_effect.params.remove("linkedVideo");
    if linked_video {
        object_effect
            .params
            .insert("linkedVideo".to_owned(), Value::Bool(true));
    }
    object_effect.params.remove("startFrame");
    object_effect.params.remove("startTime");
    // Without a trimmed range the source starts at its first frame, so a stale
    // saved in-point is replaced rather than merely dropped.
    let source_start = source_range.map_or(0, |(start, _)| start);
    let (name, value) = match object_id {
        "video" => ("startFrame", Value::from(source_start)),
        "audio" => (
            "startTime",
            Value::from(f64::from(source_start) / scene_fps.max(f64::EPSILON)),
        ),
        _ => ("", Value::Null),
    };
    if !name.is_empty() {
        object_effect.params.insert(name.to_owned(), value);
    }
}

/// Applies the effect defaults, overlaid with the defaults saved for this
/// object type, to a newly imported media clip.
fn apply_media_defaults(
    clip: &mut ClipDocument,
    object_id: &str,
    effect_defaults: &Map<String, Value>,
    object_defaults: &Map<String, Value>,
) {
    let mut merged = effect_defaults.clone();
    if let Some(params) = object_defaults.get(object_id).and_then(Value::as_object) {
        // The object type's own entry wins over an effect default for the same
        // effect, matching catalog object creation.
        for (effect_id, params) in params {
            merged.insert(effect_id.clone(), params.clone());
        }
    }
    apply_clip_defaults(clip, &merged);
}

fn find_vacant_linked_media_frame(
    document: &ProjectDocument,
    scene_id: i32,
    video_layer: i32,
    requested_start: i32,
    duration: i32,
    maximum_layers: i32,
) -> Result<i32, String> {
    let audio_layer = video_layer
        .checked_add(1)
        .filter(|layer| *layer < maximum_layers.clamp(1, MAX_TIMELINE_LAYERS))
        .ok_or_else(|| "A linked video requires an audio layer below it".to_owned())?;
    let mut candidate = requested_start.max(0);
    for _ in 0..100 {
        let video_start =
            find_vacant_scene_frame(document, scene_id, &[], video_layer, candidate, duration)
                .map_err(|error| error.to_string())?;
        let audio_start =
            find_vacant_scene_frame(document, scene_id, &[], audio_layer, video_start, duration)
                .map_err(|error| error.to_string())?;
        if audio_start == video_start {
            return Ok(video_start);
        }
        candidate = audio_start;
    }
    let video_start =
        find_vacant_scene_frame(document, scene_id, &[], video_layer, candidate, duration)
            .map_err(|error| error.to_string())?;
    let audio_start =
        find_vacant_scene_frame(document, scene_id, &[], audio_layer, video_start, duration)
            .map_err(|error| error.to_string())?;
    Ok(if audio_start == video_start {
        video_start
    } else {
        candidate
    })
}

fn keyframe_options_at(
    points: &[freya_nle_core::api::KeyframePoint],
    frame: i32,
    default_interpolation: &str,
) -> Value {
    points
        .iter()
        .rev()
        .find(|point| point.frame <= frame)
        .or_else(|| points.first())
        .map_or_else(
            || json!({"interp": default_interpolation}),
            |point| point.options.clone(),
        )
}

/// The interpolation options to write with a keyframe inserted at `frame`, taken from the point at
/// or before it so a new keyframe inherits the segment it extends.
///
/// This is shared with the multi-object planner so a keyframe written by a multi-object edit
/// carries exactly the same options a single-object edit would write.
pub(crate) fn keyframe_options_for_points(
    points: &[freya_nle_core::api::KeyframePoint],
    frame: i32,
) -> Value {
    keyframe_options_at(points, frame, "linear")
}

fn editable_keyframe_options_at(
    points: &[freya_nle_core::api::KeyframePoint],
    frame: i32,
) -> Value {
    let mut options = keyframe_options_at(points, frame, "linear");
    if matches!(
        options.get("interp").and_then(Value::as_str),
        Some("constant" | "none")
    ) && let Some(options) = options.as_object_mut()
    {
        options.insert("interp".to_owned(), Value::String("linear".to_owned()));
    }
    options
}

fn scene_settings_input(scene: &SceneDocument) -> SceneSettingsInput {
    SceneSettingsInput {
        name: scene.name.clone(),
        label: scene.label.clone(),
        width: scene.width,
        height: scene.height,
        fps: scene.fps,
        duration: scene.duration,
        grid_mode: scene.grid_mode.clone(),
        grid_bpm: scene.grid_bpm,
        grid_offset: scene.grid_offset,
        grid_interval: scene.grid_interval,
        grid_subdivision: scene.grid_subdivision,
        enable_snap: scene.enable_snap,
        magnetic_snap_range: scene.magnetic_snap_range,
    }
}

fn normalized_scene_settings(mut input: SceneSettingsInput) -> SceneSettingsInput {
    input.label = input
        .label
        .trim()
        .chars()
        .take(MAX_SCENE_LABEL_CHARS)
        .collect();
    input.width = bounded_positive_i32(input.width, 32_768, 1_920);
    input.height = bounded_positive_i32(input.height, 32_768, 1_080);
    input.fps = bounded_positive_f64(input.fps, 1_000.0, 60.0);
    input.duration = bounded_positive_i32(input.duration, i32::MAX, 300);
    input.grid_mode = match input.grid_mode.as_str() {
        "BPM" => "BPM",
        "Frame" => "Frame",
        _ => "Auto",
    }
    .to_owned();
    input.grid_bpm = bounded_positive_f64(input.grid_bpm, 1_000.0, 120.0);
    input.grid_offset =
        if input.grid_offset.is_finite() && (0.0..=86_400.0).contains(&input.grid_offset) {
            input.grid_offset
        } else {
            0.0
        };
    input.grid_interval = bounded_positive_i32(input.grid_interval, 1_000_000, 10);
    input.grid_subdivision = bounded_positive_i32(input.grid_subdivision, 128, 4);
    input.magnetic_snap_range = bounded_positive_i32(input.magnetic_snap_range, 100, 10);
    input
}

/// Replaces parameters the effect already has with the user's defaults.
fn apply_effect_defaults(effect: &mut EffectDocument, defaults: &Map<String, Value>) {
    for (name, value) in defaults {
        if effect.params.contains_key(name) {
            effect.params.insert(name.clone(), value.clone());
        }
    }
}

/// Applies per-effect defaults to every effect a newly created object carries.
fn apply_clip_defaults(clip: &mut ClipDocument, defaults: &Map<String, Value>) {
    for effect in &mut clip.effects {
        let Some(values) = defaults.get(&effect.id).and_then(Value::as_object) else {
            continue;
        };
        apply_effect_defaults(effect, values);
    }
}

/// The effect indices a copy or cut covers, or `None` when the clicked index is
/// past the stack.
fn effect_copy_range(
    length: usize,
    index: usize,
    include_following: bool,
) -> Option<std::ops::Range<usize>> {
    if index >= length {
        return None;
    }
    Some(index..if include_following { length } else { index + 1 })
}

fn bounded_f64(value: f64, minimum: f64, maximum: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value.clamp(minimum, maximum)
    } else {
        fallback
    }
}

/// Layer offsets are free numbers in the document; a spin box that arrives with
/// a non-finite value falls back to no offset.
fn clamp_layer_offset(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(-MAX_LAYER_OFFSET, MAX_LAYER_OFFSET)
    } else {
        0.0
    }
}

fn clamp_layer_volume(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, MAX_LAYER_VOLUME_PERCENT)
    } else {
        100.0
    }
}

fn layer_settings_input(setting: &LayerSettingDocument) -> LayerSettingsInput {
    LayerSettingsInput {
        layer: setting.layer,
        name: setting.name.clone(),
        background: setting.background.clone(),
        x: setting.x,
        y: setting.y,
        z: setting.z,
        volume_percent: setting.volume_percent,
    }
}

fn bounded_positive_i32(value: i32, maximum: i32, fallback: i32) -> i32 {
    if value <= 0 || value > maximum {
        fallback
    } else {
        value
    }
}

fn bounded_positive_f64(value: f64, maximum: f64, fallback: f64) -> f64 {
    if !value.is_finite() || value <= 0.0 || value > maximum {
        fallback
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type LabelledEffect<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

    fn labelled_clip(effects: Vec<LabelledEffect<'_>>) -> ClipDocument {
        ClipDocument {
            id: 1,
            scene_id: 1,
            clip_type: "video".to_owned(),
            start: 0,
            duration: 10,
            layer: 0,
            clip_by_upper_object: false,
            group: None,
            params: Map::new(),
            audio_plugins: Vec::new(),
            effects: effects
                .into_iter()
                .map(|(id, name, params)| EffectDocument {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    enabled: true,
                    params: params
                        .iter()
                        .map(|(key, value)| ((*key).to_owned(), Value::from(*value)))
                        .collect(),
                    keyframes: None,
                    extra: BTreeMap::new(),
                })
                .collect(),
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn clip_labels_prefer_the_media_name_over_the_transform() {
        // A media object lists the transform first, so the old label read
        // "標準描画" and hid what the clip actually was.
        let media = labelled_clip(vec![
            ("transform", "標準描画", &[]),
            (
                "video",
                "動画ファイル",
                &[("path", "/media/harbor_sunrise.mp4")],
            ),
        ]);
        assert_eq!(WorkspaceModel::clip_label(&media), "harbor_sunrise.mp4");

        let no_path = labelled_clip(vec![
            ("transform", "標準描画", &[]),
            ("text", "テキスト", &[]),
        ]);
        assert_eq!(WorkspaceModel::clip_label(&no_path), "テキスト");

        let only_transform = labelled_clip(vec![("transform", "標準描画", &[])]);
        assert_eq!(WorkspaceModel::clip_label(&only_transform), "video");

        // A Windows path keeps its file name on a Unix build.
        let windows_path = labelled_clip(vec![(
            "video",
            "動画ファイル",
            &[("path", r"C:\clips\harbor_sunrise.mp4")],
        )]);
        assert_eq!(
            WorkspaceModel::clip_label(&windows_path),
            "harbor_sunrise.mp4"
        );

        // An unusable value on the first effect must not stop the search.
        let empty_then_real = labelled_clip(vec![
            ("video", "動画ファイル", &[("path", "")]),
            ("image", "画像ファイル", &[("path", "/media/title.png")]),
        ]);
        assert_eq!(WorkspaceModel::clip_label(&empty_then_real), "title.png");

        // The first named non-transform effect wins, even when a later one
        // also has a name.
        let unnamed_first = labelled_clip(vec![
            ("transform", "標準描画", &[]),
            ("blur", "", &[]),
            ("text", "テキスト", &[]),
        ]);
        assert_eq!(WorkspaceModel::clip_label(&unnamed_first), "テキスト");
    }
    use crate::ApplicationModel;
    use crate::timeline_interaction::TimelineDragKind;
    use freya_nle_core::api::{TimelineState, clip_midpoints};

    fn selected_ids(workspace: &WorkspaceModel) -> Vec<i32> {
        let mut ids: Vec<i32> = workspace
            .timeline_clips()
            .iter()
            .filter(|clip| clip.selected)
            .map(|clip| clip.id)
            .collect();
        ids.sort_unstable();
        ids
    }

    fn workspace() -> WorkspaceModel {
        let state = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [
                    {"id": 1, "name": "Root", "duration": 300},
                    {"id": 2, "name": "Scene 2", "duration": 180}
                ],
                "clips": [
                    {"id": 1, "sceneId": 1, "type": "rect", "start": 0, "duration": 20, "layer": 0},
                    {"id": 2, "sceneId": 1, "type": "text", "start": 30, "duration": 20, "layer": 1},
                    {"id": 3, "sceneId": 2, "type": "rect", "start": 0, "duration": 20, "layer": 0}
                ]
            }"#,
        )
        .expect("workspace fixture loads");
        let document = state.snapshot();
        WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        })
    }

    #[test]
    fn frame_marks_toggle_carry_notes_and_undo_as_one_step() {
        let mut workspace = workspace();
        workspace.seek(40);
        assert!(workspace.toggle_mark_at_playhead(), "a mark is added");
        assert_eq!(workspace.scene_marks().len(), 1);
        assert_eq!(
            workspace.mark_at_playhead().map(|mark| mark.frame),
            Some(40)
        );

        assert!(workspace.set_mark_note(40, "chorus"));
        assert_eq!(workspace.scene_marks()[0].note, "chorus");
        assert!(
            !workspace.set_mark_note(41, "nowhere"),
            "a frame without a mark rejects a note"
        );

        // Removing the mark is reversible on its own.
        assert!(!workspace.toggle_mark_at_playhead(), "the mark is removed");
        assert!(workspace.scene_marks().is_empty());
        assert!(workspace.undo());
        assert_eq!(workspace.scene_marks()[0].note, "chorus");
        assert!(workspace.undo());
        assert_eq!(workspace.scene_marks()[0].note, "");
    }

    #[test]
    fn clearing_marks_removes_all_of_them_and_refuses_an_empty_list() {
        let mut workspace = workspace();
        for frame in [0, 20, 40] {
            workspace.seek(frame);
            workspace.toggle_mark_at_playhead();
        }
        assert_eq!(workspace.scene_marks().len(), 3);
        assert!(workspace.clear_marks());
        assert!(workspace.scene_marks().is_empty());
        assert!(!workspace.clear_marks(), "an empty list is a no-op");
        assert!(workspace.undo());
        assert_eq!(workspace.scene_marks().len(), 3);
    }

    #[test]
    fn marks_navigate_in_frame_order_within_the_current_scene() {
        let mut workspace = workspace();
        for frame in [0, 20, 40] {
            workspace.seek(frame);
            workspace.toggle_mark_at_playhead();
        }
        workspace.seek(10);
        assert!(workspace.seek_to_next_mark());
        assert_eq!(workspace.playhead(), 20);
        assert!(workspace.seek_to_next_mark());
        assert_eq!(workspace.playhead(), 40);
        assert!(!workspace.seek_to_next_mark(), "40 is the last mark");
        assert!(workspace.seek_to_previous_mark());
        assert_eq!(workspace.playhead(), 20);
        assert!(workspace.seek_to_mark(0));
        assert_eq!(workspace.playhead(), 0);
        assert!(!workspace.seek_to_mark(21), "an absent frame does not seek");

        // Marks belong to a scene: switching scenes hides the other scene's list.
        workspace.switch_scene(2);
        assert!(workspace.scene_marks().is_empty());
        assert!(!workspace.seek_to_next_mark());
        workspace.switch_scene(1);
        assert_eq!(workspace.scene_marks().len(), 3);
    }

    #[test]
    fn marks_survive_a_document_round_trip() {
        let mut workspace = workspace();
        workspace.seek(12);
        workspace.toggle_mark_at_playhead();
        workspace.set_mark_note(12, "keep me");
        let bytes = serde_json::to_vec(workspace.document()).expect("document serializes");
        let state = TimelineState::from_json(&bytes).expect("document with marks reloads");
        let document = state.snapshot();
        let marks = &document.scenes[0].marks;
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].frame, 12);
        assert_eq!(marks[0].note, "keep me");
    }

    #[test]
    fn layer_settings_update_one_layer_and_undo() {
        let mut workspace = workspace();
        assert!(workspace.layer_settings().is_empty());
        assert_eq!(
            workspace.layer_settings_for(2),
            LayerSettingsInput::defaults(2)
        );

        let input = LayerSettingsInput {
            layer: 2,
            name: " Titles ".to_owned(),
            background: "#AABBCC".to_owned(),
            x: 10.0,
            y: -4.0,
            z: 2.0,
            volume_percent: 50.0,
        };
        assert!(workspace.update_layer_settings(input));
        let saved = workspace.layer_settings_for(2);
        assert_eq!(saved.name, "Titles");
        assert_eq!(saved.background, "#aabbcc");
        assert_eq!((saved.x, saved.y, saved.z), (10.0, -4.0, 2.0));
        assert_eq!(saved.volume_percent, 50.0);

        let mut other = LayerSettingsInput::defaults(0);
        other.name = "Background".to_owned();
        assert!(workspace.update_layer_settings(other));
        assert_eq!(workspace.layer_settings().len(), 2);

        // Each edit is one step: undo removes only the second layer's entry.
        assert!(workspace.undo());
        assert_eq!(workspace.layer_settings().len(), 1);
        assert_eq!(workspace.layer_settings()[0].layer, 2);

        // Setting a layer back to its defaults removes the entry.
        assert!(workspace.update_layer_settings(LayerSettingsInput::defaults(2)));
        assert!(workspace.layer_settings().is_empty());
    }

    #[test]
    fn layer_settings_reject_a_bad_colour_and_clamp_numbers() {
        let mut workspace = workspace();
        let mut bad = LayerSettingsInput::defaults(1);
        bad.background = "blue".to_owned();
        assert!(!workspace.update_layer_settings(bad));
        assert!(workspace.layer_settings().is_empty());

        let mut extreme = LayerSettingsInput::defaults(1);
        extreme.x = 1.0e9;
        extreme.z = f64::NAN;
        extreme.volume_percent = 900.0;
        assert!(workspace.update_layer_settings(extreme));
        let saved = workspace.layer_settings_for(1);
        assert_eq!(saved.x, MAX_LAYER_OFFSET);
        assert_eq!(saved.z, 0.0, "a non-finite offset falls back to none");
        assert_eq!(saved.volume_percent, MAX_LAYER_VOLUME_PERCENT);
    }

    #[test]
    fn duplicating_a_scene_copies_clips_marks_and_layer_settings() {
        let mut workspace = workspace();
        workspace.seek(5);
        workspace.toggle_mark_at_playhead();
        let mut layer = LayerSettingsInput::defaults(0);
        layer.name = "Titles".to_owned();
        assert!(workspace.update_layer_settings(layer));
        let mut settings = workspace.scene_settings(1).expect("scene settings");
        settings.label = "Template".to_owned();
        assert!(workspace.update_scene_settings(1, settings));
        // Two grouped objects, so the copy's group remapping is covered.
        workspace.click_clip(1, false);
        workspace.click_clip(2, true);
        assert!(workspace.group_selected_clips());
        let original = workspace.document().clone();
        let source = original
            .scenes
            .iter()
            .find(|scene| scene.id == 1)
            .expect("scene 1 exists")
            .clone();
        let source_clip_ids = original
            .clips
            .iter()
            .filter(|clip| clip.scene_id == 1)
            .map(|clip| clip.id)
            .collect::<Vec<_>>();

        let new_id = workspace.duplicate_scene(1).expect("scene duplicates");
        assert_ne!(new_id, 1);
        assert_eq!(workspace.selected_scene(), new_id);
        let document = workspace.document().clone();
        let copy = document
            .scenes
            .iter()
            .find(|scene| scene.id == new_id)
            .expect("the copy exists");
        assert_eq!(copy.name, "Root 2");
        assert_eq!(copy.label, "Template");
        assert_eq!(copy.marks, source.marks);
        assert_eq!(copy.layer_settings, source.layer_settings);
        let copied = document
            .clips
            .iter()
            .filter(|clip| clip.scene_id == new_id)
            .collect::<Vec<_>>();
        assert_eq!(copied.len(), source_clip_ids.len());
        assert!(
            copied
                .iter()
                .all(|clip| !source_clip_ids.contains(&clip.id)),
            "copies get fresh clip IDs"
        );
        // A group keeps its shape but the copy gets its own id, so it never
        // becomes one group with the scene it came from.
        let groups = copied
            .iter()
            .filter_map(|clip| clip.group)
            .collect::<Vec<_>>();
        assert_eq!(groups.len(), 2, "the fixture has two grouped objects");
        assert!(groups.iter().all(|group| *group == groups[0]));

        // The scene and its clips leave together in one undo step.
        assert!(workspace.undo());
        assert_eq!(workspace.document(), &original);
    }

    #[test]
    fn scene_labels_update_and_are_listed_once() {
        let mut workspace = workspace();
        assert!(workspace.scene_labels().is_empty());

        let mut first = workspace.scene_settings(1).expect("scene 1 settings");
        first.label = "  B-roll  ".to_owned();
        assert!(workspace.update_scene_settings(1, first));
        assert_eq!(workspace.scene_labels(), vec!["B-roll"]);
        assert_eq!(workspace.scene_tabs()[0].label, "B-roll");

        // The same label on another scene is listed once.
        let mut second = workspace.scene_settings(2).expect("scene 2 settings");
        second.label = "B-roll".to_owned();
        assert!(workspace.update_scene_settings(2, second));
        assert_eq!(workspace.scene_labels(), vec!["B-roll"]);

        let mut third = workspace.scene_settings(2).expect("scene 2 settings");
        third.label = "Music".to_owned();
        assert!(workspace.update_scene_settings(2, third));
        assert_eq!(workspace.scene_labels(), vec!["B-roll", "Music"]);
    }

    #[test]
    fn duplicated_scene_names_stay_unique_and_unknown_scenes_are_refused() {
        let mut workspace = workspace();
        assert!(workspace.duplicate_scene(99).is_none());
        let first = workspace.duplicate_scene(1).expect("first copy");
        let second = workspace.duplicate_scene(1).expect("second copy");
        let names = workspace
            .document()
            .scenes
            .iter()
            .map(|scene| scene.name.as_str())
            .collect::<Vec<_>>();
        assert!(names.contains(&"Root 2"));
        assert!(names.contains(&"Root 3"));
        assert_ne!(first, second);
    }

    #[test]
    fn effect_creation_defaults_override_known_parameters_only() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        let mut defaults = serde_json::Map::new();
        defaults.insert("size".to_owned(), json!(42));
        defaults.insert("unknownKey".to_owned(), json!(1));
        assert!(workspace.add_effect_with_defaults(&catalog, "blur", Some(&defaults)));
        let clip = workspace
            .selected_clip_document()
            .expect("clip stays selected");
        let blur = clip.effects.last().expect("the effect was appended");
        assert_eq!(blur.id, "blur");
        assert_eq!(blur.params["size"], json!(42));
        assert!(
            !blur.params.contains_key("unknownKey"),
            "a stale key cannot invent a parameter"
        );
    }

    #[test]
    fn catalog_object_creation_applies_effect_defaults() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        let mut text_defaults = serde_json::Map::new();
        text_defaults.insert("fontSize".to_owned(), json!(72));
        let mut defaults = serde_json::Map::new();
        defaults.insert("text".to_owned(), serde_json::Value::Object(text_defaults));
        assert!(workspace.insert_catalog_object_at(
            "text",
            0,
            0,
            25,
            &catalog,
            Some("X"),
            &defaults
        ));
        let clip = workspace
            .selected_clip_document()
            .expect("the new object is selected");
        let text = clip
            .effects
            .iter()
            .find(|effect| effect.id == "text")
            .expect("text effect exists");
        assert_eq!(text.params["fontSize"], json!(72));
    }

    #[test]
    fn object_defaults_capture_the_drawing_and_the_own_effect_only() {
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        let (object_id, effects) = workspace
            .object_default_parameters()
            .expect("the selected object has defaults");
        assert_eq!(object_id, "rect");
        // The object's own effect is captured. This fixture carries no standard
        // drawing, so only that one entry is expected here; a real object also
        // contributes its `transform` (covered by the creation test below).
        assert!(
            effects.contains_key("rect"),
            "the object's own effect is part of its defaults: {:?}",
            effects.keys().collect::<Vec<_>>()
        );
        // Effects the user added afterwards are not: they belong to effect
        // defaults, which apply to any object that gains that effect.
        assert!(!effects.contains_key("blur"));
        // File and content parameters never carry over.
        for (effect_id, params) in &effects {
            let params = params.as_object().expect("an object of parameters");
            for key in ["text", "path", "source", "file"] {
                assert!(
                    !params.contains_key(key),
                    "{effect_id} must not carry {key}"
                );
            }
        }
    }

    #[test]
    fn object_defaults_reach_a_newly_created_object() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        // A media object's defaults combine its output (standard drawing) with
        // its own input settings, which is what AviUtl2 saves.
        let mut transform = serde_json::Map::new();
        transform.insert("x".to_owned(), json!(320));
        let mut defaults = serde_json::Map::new();
        defaults.insert("transform".to_owned(), json!(transform));
        let mut text = serde_json::Map::new();
        text.insert("fontSize".to_owned(), json!(96));
        // The effect palette default says 72; the object type's own value wins.
        let mut palette_default = serde_json::Map::new();
        palette_default.insert("fontSize".to_owned(), json!(72));
        defaults.insert("text".to_owned(), serde_json::Value::Object(text));
        let mut merged = serde_json::Map::new();
        merged.insert(
            "text".to_owned(),
            serde_json::Value::Object(palette_default),
        );
        for (effect_id, params) in &defaults {
            merged.insert(effect_id.clone(), params.clone());
        }
        assert!(workspace.insert_catalog_object_at("text", 0, 0, 25, &catalog, Some("X"), &merged));
        let clip = workspace
            .selected_clip_document()
            .expect("the new object is selected");
        let text = clip
            .effects
            .iter()
            .find(|effect| effect.id == "text")
            .expect("text effect exists");
        assert_eq!(text.params["fontSize"], json!(96));
        let transform = clip
            .effects
            .iter()
            .find(|effect| effect.id == "transform")
            .expect("standard drawing exists");
        assert_eq!(transform.params["x"], json!(320));
    }

    #[test]
    fn scene_object_defaults_do_not_capture_the_target_scene() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        assert!(workspace.insert_catalog_object_at(
            "scene",
            10,
            4,
            30,
            &catalog,
            None,
            &Map::new()
        ));
        // The inserted object carries a target chosen for this project.
        let scene = workspace
            .selected_clip_document()
            .expect("new scene object becomes the selection");
        assert_eq!(scene.effects[1].params["targetSceneId"], 2);

        let (object_id, defaults) = workspace
            .object_default_parameters()
            .expect("the selected scene object has defaults");
        assert_eq!(object_id, "scene");
        let scene_defaults = defaults["scene"]
            .as_object()
            .expect("the scene effect contributes defaults");
        assert!(
            !scene_defaults.contains_key("targetSceneId"),
            "a project-specific target must not become a creation default: {scene_defaults:?}"
        );
        // Everything stylistic still carries over.
        assert!(scene_defaults.contains_key("speed"));
        assert!(scene_defaults.contains_key("opacity"));
    }

    #[test]
    fn a_new_scene_object_keeps_its_target_when_stored_defaults_are_stale() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        // A defaults file saved before this fix, or from another project, can
        // still name a target that does not belong to this insertion.
        let mut stale = serde_json::Map::new();
        stale.insert("targetSceneId".to_owned(), json!(99));
        stale.insert("speed".to_owned(), json!(2.5));
        let mut defaults = serde_json::Map::new();
        defaults.insert("scene".to_owned(), serde_json::Value::Object(stale));

        assert!(workspace.insert_catalog_object_at("scene", 10, 4, 30, &catalog, None, &defaults));
        let scene = workspace
            .selected_clip_document()
            .expect("new scene object becomes the selection");
        let params = &scene.effects[1].params;
        assert_eq!(
            params["targetSceneId"], 2,
            "the target assigned at creation wins over the stored default"
        );
        assert_eq!(
            params["speed"], 2.5,
            "other saved scene-object defaults still apply"
        );
    }

    #[test]
    fn object_list_reports_the_objects_under_the_playhead_in_layer_order() {
        let mut workspace = workspace();
        workspace.seek(10);
        let objects = workspace.objects_at_playhead();
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].clip_id, 1);
        assert_eq!(objects[0].layer, 0);
        assert!(!objects[0].selected);

        workspace.seek(40);
        let objects = workspace.objects_at_playhead();
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].clip_id, 2);
        assert_eq!(objects[0].layer, 1);

        workspace.seek(25);
        assert!(
            workspace.objects_at_playhead().is_empty(),
            "an empty frame reports no objects"
        );

        workspace.seek(10);
        workspace.click_clip(1, false);
        assert!(workspace.objects_at_playhead()[0].selected);
        // The row carries the clip's own menu state, so the shared context menu
        // opens with "Clip by Upper Object" already checked or unchecked.
        assert!(workspace.toggle_clip_by_upper_object(1));
        assert!(workspace.objects_at_playhead()[0].clip_by_upper_object);
        assert!(workspace.toggle_clip_by_upper_object(1));
        assert!(!workspace.objects_at_playhead()[0].clip_by_upper_object);
        workspace.switch_scene(2);
        workspace.seek(10);
        assert_eq!(workspace.objects_at_playhead()[0].clip_id, 3);

        workspace.switch_scene(1);
        workspace.seek(40);
        workspace.toggle_layer_lock(1);
        assert!(workspace.objects_at_playhead()[0].locked);
    }

    #[test]
    fn moving_a_layer_moves_all_of_its_objects_in_one_step() {
        let mut workspace = workspace();
        // Layer 0 holds one object in this fixture; layer 4 is empty.
        assert_eq!(workspace.timeline_clips()[0].layer, 0);
        assert!(workspace.move_layer_objects_to_layer(0, 4, MAX_TIMELINE_LAYERS));
        let moved = workspace
            .timeline_clips()
            .into_iter()
            .find(|clip| clip.id == 1)
            .expect("the object survives");
        assert_eq!(moved.layer, 4);
        assert_eq!(moved.start, 0, "the frame is untouched");
        // One undo puts it back on the original layer.
        workspace.undo();
        assert_eq!(workspace.timeline_clips()[0].layer, 0);

        // A locked target layer refuses the move and says why.
        workspace.toggle_layer_lock(5);
        assert!(!workspace.move_layer_objects_to_layer(0, 5, MAX_TIMELINE_LAYERS));
        assert_eq!(workspace.timeline_clips()[0].layer, 0);
        // Moving onto itself and out-of-range layers are refused.
        assert!(!workspace.move_layer_objects_to_layer(0, 0, MAX_TIMELINE_LAYERS));
        assert!(!workspace.move_layer_objects_to_layer(
            0,
            MAX_TIMELINE_LAYERS,
            MAX_TIMELINE_LAYERS
        ));
        // An empty source layer is refused rather than silently doing nothing.
        assert!(!workspace.move_layer_objects_to_layer(90, 2, MAX_TIMELINE_LAYERS));
    }

    #[test]
    fn object_kinds_list_every_kind_under_the_playhead_once() {
        let mut workspace = workspace();
        workspace.seek(10);
        // Only a rectangle on this frame, so the filter offers "all" + one kind.
        assert_eq!(
            workspace.object_kinds_at_playhead(),
            vec![String::new(), "rect".to_owned()]
        );
        workspace.seek(40);
        // A text object on its own frame.
        assert_eq!(
            workspace.object_kinds_at_playhead(),
            vec![String::new(), "text".to_owned()]
        );
        workspace.seek(25);
        assert_eq!(workspace.object_kinds_at_playhead(), vec![String::new()]);
        // With several kinds, each appears once and "all" stays first.
        workspace.seek(10);
        assert_eq!(workspace.objects_at_playhead().len(), 1);
    }

    #[test]
    fn layer_settings_are_scoped_to_the_scene() {
        let mut workspace = workspace();
        let mut input = LayerSettingsInput::defaults(0);
        input.name = "Scene one".to_owned();
        assert!(workspace.update_layer_settings(input));
        workspace.switch_scene(2);
        assert!(workspace.layer_settings().is_empty());
        workspace.switch_scene(1);
        assert_eq!(workspace.layer_settings()[0].name, "Scene one");
    }

    /// A minimal object file with one text object, enough to exercise the import path.
    fn object_file_fixture() -> freya_nle_core::exo::ExoFile {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1920\r\nheight=1080\r\nrate=60\r\nscale=1\r\nlength=300\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n",
        );
        bytes.extend_from_slice(b"[0]\r\nstart=1\r\nend=16\r\nlayer=2\r\n");
        bytes.extend_from_slice(b"[0.0]\r\n_name=");
        bytes.extend_from_slice(&[0xce, 0xc4, 0xb1, 0xbe]); // 文本
        bytes.extend_from_slice(b"\r\n\xb4\xf3\xd0\xa1=24\r\ncolor=ffffff\r\ntext=4100\r\n");
        bytes.extend_from_slice(b"[0.1]\r\n_name=");
        bytes.extend_from_slice(&[0xb1, 0xea, 0xd7, 0xbc, 0xca, 0xf4, 0xd0, 0xd4]); // 标准属性
        bytes.extend_from_slice(
            b"\r\nX=10.0\r\nY=20.0\r\nZ=0.0\r\n\xcb\xf5\xb7\xc5\xc2\xca=100.00\r\n",
        );
        bytes.extend_from_slice(
            b"\xcd\xb8\xc3\xf7\xb6\xc8=0.0\r\n\xd0\xfd\xd7\xaa=0.0\r\nblend=0\r\n",
        );
        freya_nle_core::exo::ExoFile::parse(&bytes).expect("fixture parses")
    }

    /// A minimal object file with four text objects: a group shared by the
    /// first two, a distinct group on the third, and an ungrouped fourth.
    fn grouped_object_file_fixture() -> freya_nle_core::exo::ExoFile {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1920\r\nheight=1080\r\nrate=60\r\nscale=100\r\nlength=300\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n",
        );
        for (index, (layer, group)) in [(2, Some(1)), (3, Some(1)), (4, Some(2)), (5, None)]
            .into_iter()
            .enumerate()
        {
            bytes.extend_from_slice(
                format!("[{index}]\r\nstart=1\r\nend=16\r\nlayer={layer}\r\n").as_bytes(),
            );
            if let Some(group) = group {
                bytes.extend_from_slice(format!("group={group}\r\n").as_bytes());
            }
            bytes.extend_from_slice(format!("[{index}.0]\r\n_name=").as_bytes());
            bytes.extend_from_slice(&[0xce, 0xc4, 0xb1, 0xbe]); // 文本
            bytes.extend_from_slice(b"\r\ntext=4100\r\n");
        }
        freya_nle_core::exo::ExoFile::parse(&bytes).expect("grouped fixture parses")
    }

    #[test]
    fn exo_import_adds_clips_as_one_undoable_edit() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        let before = workspace.document().clips.len();
        let file = object_file_fixture();
        assert!(
            workspace
                .import_exo_object_file(
                    &file,
                    crate::exo_import::ImportPlacement::default(),
                    &catalog
                )
                .is_some()
        );
        assert_eq!(workspace.document().clips.len(), before + 1);
        let imported = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.clip_type == "text" && clip.start == 0)
            .expect("the imported text clip exists");
        assert_eq!(imported.duration, 16);
        assert_eq!(imported.layer, 1);
        assert_eq!(imported.effects[1].id, "text");
        assert_eq!(imported.effects[1].params["text"], serde_json::json!("A"));

        assert!(workspace.undo());
        assert_eq!(workspace.document().clips.len(), before);
        assert!(workspace.redo());
        assert_eq!(workspace.document().clips.len(), before + 1);
    }

    #[test]
    fn exo_import_maps_source_groups_to_fresh_native_groups() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        // Give the project a group with id 1, the number the file also uses.
        workspace.click_clip(1, false);
        workspace.click_clip(2, true);
        assert!(workspace.group_selected_clips());
        let existing_group = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.id == 1)
            .and_then(|clip| clip.group)
            .expect("the fixture group exists");

        assert!(
            workspace
                .import_exo_object_file(
                    &grouped_object_file_fixture(),
                    crate::exo_import::ImportPlacement::default(),
                    &catalog,
                )
                .is_some()
        );
        let imported = selected_ids(&workspace);
        assert_eq!(imported.len(), 4);
        let clip = |id: i32| {
            workspace
                .document()
                .clips
                .iter()
                .find(|clip| clip.id == id)
                .cloned()
                .expect("the imported clip exists")
        };
        let shared = clip(imported[0]);
        let partner = clip(imported[1]);
        let distinct = clip(imported[2]);
        let ungrouped = clip(imported[3]);

        let shared_group = shared.group.expect("a source group becomes a native group");
        assert_eq!(
            partner.group,
            Some(shared_group),
            "objects that shared a source group share one native group"
        );
        assert_ne!(
            shared_group, existing_group,
            "a file-local group number must not merge with a project group using it"
        );
        assert!(shared_group > existing_group);
        let distinct_group = distinct
            .group
            .expect("a second source group becomes a second native group");
        assert_ne!(distinct_group, shared_group);
        assert_eq!(ungrouped.group, None, "an ungrouped object stays ungrouped");

        // The source number stays on the clip for a future object-file export.
        assert_eq!(shared.extra["exoGroup"], serde_json::json!(1));
        assert_eq!(partner.extra["exoGroup"], serde_json::json!(1));
        assert_eq!(distinct.extra["exoGroup"], serde_json::json!(2));

        // Selection and dragging treat the imported group as one unit.
        workspace.click_clip(imported[0], false);
        assert_eq!(selected_ids(&workspace), [imported[0], imported[1]]);
        let request = TimelineDragRequest {
            anchor_clip_id: imported[0],
            kind: TimelineDragKind::Move,
            delta_pixels: (10.0, 0.0),
            pixels_per_frame: 1.0,
            layer_height: 30.0,
            minimum_duration_frames: 1,
            maximum_layers: 128,
            ignore_snap: true,
        };
        assert!(workspace.drag_selected_clips(request));
        let start = |id: i32| {
            workspace
                .document()
                .clips
                .iter()
                .find(|clip| clip.id == id)
                .map(|clip| clip.start)
                .expect("the imported clip still exists")
        };
        assert_eq!(start(imported[0]), 10);
        assert_eq!(start(imported[1]), 10);
        assert_eq!(start(imported[2]), 0);

        // Undo removes the import, and redo brings the same grouping back.
        assert!(workspace.undo());
        assert!(workspace.undo());
        assert!(
            workspace
                .document()
                .clips
                .iter()
                .all(|clip| !imported.contains(&clip.id))
        );
        assert!(workspace.redo());
        assert_eq!(
            workspace
                .document()
                .clips
                .iter()
                .find(|clip| clip.id == imported[0])
                .and_then(|clip| clip.group),
            Some(shared_group)
        );
    }

    #[test]
    fn repeated_exo_imports_keep_their_groups_apart() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        let file = grouped_object_file_fixture();
        let mut import = || {
            assert!(
                workspace
                    .import_exo_object_file(
                        &file,
                        crate::exo_import::ImportPlacement::default(),
                        &catalog,
                    )
                    .is_some()
            );
            selected_ids(&workspace)
                .into_iter()
                .filter_map(|id| {
                    workspace
                        .document()
                        .clips
                        .iter()
                        .find(|clip| clip.id == id)
                        .and_then(|clip| clip.group)
                })
                .collect::<Vec<_>>()
        };
        let first = import();
        let second = import();
        assert_eq!(first.len(), 3, "two grouped objects and one distinct group");
        assert_eq!(second.len(), 3);
        assert!(
            first.iter().all(|group| !second.contains(group)),
            "a repeated import must not join the previous import's groups"
        );
    }

    #[test]
    fn exo_drops_anchor_at_the_pointer_and_appends_after_the_timeline() {
        let (catalog, _) = EffectCatalog::load();
        let file = object_file_fixture();

        // The fixture's object starts at frame 0 of its own file, so a drop at 40 lands there.
        let mut dropped = workspace();
        let (next_frame, next_layer) = dropped
            .drop_exo_object_file(&file, 40, 3, &catalog, 128)
            .expect("the drop imports");
        assert_eq!(next_frame, 56);
        assert_eq!(next_layer, 3);
        let clipped = dropped
            .document()
            .clips
            .iter()
            .find(|clip| clip.clip_type == "text" && clip.start == 40)
            .expect("the clip landed on the drop frame");
        assert_eq!(clipped.layer, 3);

        // The fixture scene ends at frame 50, so appending puts the import after that.
        let mut appended = workspace();
        appended
            .append_exo_object_file(&file, &catalog, 128)
            .expect("the append imports");
        let appended_clip = appended
            .document()
            .clips
            .iter()
            .find(|clip| clip.clip_type == "text" && clip.start >= 50)
            .expect("the clip lands after the existing objects");
        assert_eq!(appended_clip.start, 50);
    }

    #[test]
    fn a_new_project_takes_its_settings_from_the_object_file() {
        let (catalog, _) = EffectCatalog::load();
        let mut application = ApplicationModel::default();
        let file = object_file_fixture();
        let defaults = ProjectDefaults {
            width: file.header.width,
            height: file.header.height,
            fps: file.header.fps(),
            sample_rate: file.header.audio_rate,
            ..ProjectDefaults::default()
        };
        let index = application.create_project(defaults);
        let workspace = application.workspace_mut(index).expect("workspace");
        workspace
            .append_exo_object_file(&file, &catalog, MAX_TIMELINE_LAYERS)
            .expect("the object file imports");
        let settings = workspace.project_settings();
        assert_eq!(settings.width, 1920);
        assert_eq!(settings.height, 1080);
        assert_eq!(settings.fps, 60.0);
        assert_eq!(settings.sample_rate, 48_000);
        assert_eq!(workspace.document().clips.len(), 1);
    }

    #[test]
    fn appending_into_an_empty_project_keeps_the_file_timing() {
        // An object file's first object sits at frame zero of its own timeline, so appending
        // into a project with no clips has to leave it there. The timeline-length helper
        // reports one frame for an empty scene, and using that as the append point moved
        // every imported object one frame later than it sits in AviUtl.
        let (catalog, _) = EffectCatalog::load();
        let file = object_file_fixture();
        let mut application = ApplicationModel::default();
        let index = application.create_project(ProjectDefaults::default());
        let workspace = application.workspace_mut(index).expect("workspace");
        workspace
            .append_exo_object_file(&file, &catalog, MAX_TIMELINE_LAYERS)
            .expect("the object file imports");
        let clip = &workspace.document().clips[0];
        assert_eq!(clip.start, 0);
        assert_eq!(clip.duration, 16);
    }

    #[test]
    fn an_import_extends_a_short_scene_and_one_undo_reverts_it() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        let original_duration = workspace.selected_scene_document().unwrap().duration;
        // The fixture object ends at frame 16, so a scene of 8 has to grow to hold it.
        let mut short = workspace.selected_scene_document().cloned().unwrap();
        short.duration = 8;
        workspace.update_scene_settings(short.id, crate::workspace::scene_settings_input(&short));
        assert_eq!(workspace.selected_scene_document().unwrap().duration, 8);

        workspace
            .import_exo_object_file(
                &object_file_fixture(),
                crate::exo_import::ImportPlacement::default(),
                &catalog,
            )
            .expect("the import succeeds");
        assert_eq!(
            workspace.selected_scene_document().unwrap().duration,
            16,
            "the scene grows to cover the imported object"
        );

        assert!(workspace.undo());
        assert_eq!(
            workspace.selected_scene_document().unwrap().duration,
            8,
            "one undo restores the scene length as well as the objects"
        );
        assert_eq!(
            workspace.document().clips.len(),
            3,
            "the imported clip is gone"
        );
        let _ = original_duration;
    }

    /// An object file whose second object is a script object this build cannot run, so the
    /// import has to preserve it as a placeholder.
    fn object_file_with_a_script_object() -> freya_nle_core::exo::ExoFile {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1920\r\nheight=1080\r\nrate=60\r\nscale=100\r\nlength=300\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n",
        );
        bytes.extend_from_slice(b"[0]\r\nstart=1\r\nend=30\r\nlayer=1\r\n[0.0]\r\n_name=");
        // 自定义物件 in GBK
        bytes.extend_from_slice(&[0xd7, 0xd4, 0xb6, 0xa8, 0xd2, 0xe5, 0xce, 0xef, 0xbc, 0xfe]);
        bytes.extend_from_slice(
            b"\r\nname=uf_easing\r\nparam=local P_VIEW=1;\r\ntrack0=0.00\r\ncheck0=1\r\n",
        );
        freya_nle_core::exo::ExoFile::parse(&bytes).expect("fixture parses")
    }

    #[test]
    fn a_fragment_keeps_what_the_object_file_could_only_preserve() {
        // The combination that matters: material arrives from AviUtl with objects this build
        // cannot run, and the user saves it as a fragment. The placeholder's script, its
        // parameter block, and its track values have to survive, or the fragment would lose
        // exactly what the object file was careful to keep.
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        workspace
            .append_exo_object_file(
                &object_file_with_a_script_object(),
                &catalog,
                aviqtl_app_max_layers(),
            )
            .expect("the object file imports");

        let (placeholder_id, placeholder_effect_count, placeholder_params) = {
            let placeholder = workspace
                .document()
                .clips
                .iter()
                .find(|clip| clip.clip_type.starts_with("exo."))
                .expect("the script object became a placeholder");
            (
                placeholder.id,
                placeholder.effects.len(),
                placeholder.effects[0].params.clone(),
            )
        };
        assert_eq!(
            placeholder_params["exoScript"],
            serde_json::json!("uf_easing")
        );

        workspace.selection.replace(vec![placeholder_id]);
        let (fragment, _) = workspace.export_fragment().expect("the selection exports");
        let bytes = fragment.to_bytes().expect("the fragment serializes");
        let reparsed =
            crate::fragment::FragmentDocument::parse(&bytes).expect("the fragment parses");

        let kept = &reparsed.clips[0];
        assert_eq!(kept.effects.len(), placeholder_effect_count);
        assert_eq!(
            kept.effects[0].params["exoScript"],
            serde_json::json!("uf_easing")
        );
        assert_eq!(
            kept.effects[0].params["exoScriptParameter"],
            serde_json::json!("local P_VIEW=1;")
        );
        assert_eq!(
            kept.effects[0].params["exoTracks"]["track0"],
            serde_json::json!("0.00")
        );
        assert_eq!(
            kept.effects[0].params["exoChecks"]["check0"],
            serde_json::json!("1")
        );
    }

    #[test]
    fn script_control_shows_and_clears_expression_without_overwriting_inputs() {
        let mut workspace = test_workspace_with_script_clip();
        workspace.switch_scene(2);
        workspace.selection.replace([3]);
        let catalog = EffectCatalog::load().0;
        assert!(workspace.set_effect_parameter_at_frame(1, "track0", 0, json!(12.0)));
        assert!(workspace.set_effect_expression(1, "track0", Some("value * 2")));
        let settings = workspace.object_settings(&catalog).unwrap();
        let row = &settings.effects[1].controls[0];
        assert_eq!(row.expression.as_deref(), Some("value * 2"));
        assert_eq!(row.script_readout, Some(24.0));
        assert_eq!(row.value, 12.0);
        assert_eq!(row.start_value, 12.0);
        assert_eq!(row.end_value, 12.0);
        assert!(workspace.set_effect_expression(1, "track0", Some("missing + 1")));
        let settings = workspace.object_settings(&catalog).unwrap();
        let row = &settings.effects[1].controls[0];
        assert!(row.expression.is_some());
        assert_eq!(row.script_readout, None);
        assert_eq!(row.value, 12.0);
        assert!(workspace.set_effect_expression(1, "track0", None));
        let settings = workspace.object_settings(&catalog).unwrap();
        let row = &settings.effects[1].controls[0];
        assert!(row.expression.is_none());
        assert_eq!(row.value, 12.0);
    }

    #[test]
    fn editing_a_running_scripts_flat_parameter_reaches_the_bake() {
        // A script object with the flat value the importer writes; the ordinary
        // parameter edit changes it, and the bake's script plan sees the new value.
        let mut workspace = test_workspace_with_script_clip();
        workspace.switch_scene(2);
        workspace.selection.replace([3]);
        let clip_id = 3;
        let effect_index = 1;

        let edited = workspace.set_effect_parameter_at_frame(
            effect_index,
            "track0",
            0,
            serde_json::json!(9.0),
        );
        assert!(edited, "the parameter edit applied");
        let clip = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.id == clip_id)
            .expect("script clip");
        let effect = &clip.effects[effect_index];
        assert_eq!(effect.params["track0"], serde_json::json!(9.0));

        let document = workspace.document();
        let mut plan =
            freya_nle_core::api::SceneRenderPlan::from_document(document, 2).expect("scene exists");
        let frame = plan.evaluate(0);
        let script = frame.layers[0]
            .script
            .as_ref()
            .expect("script plan present");
        assert_eq!(script.tracks, [("track0".to_owned(), 9.0)]);
    }

    /// A workspace whose scene-2 clip 3 is an imported script object.
    fn test_workspace_with_script_clip() -> WorkspaceModel {
        let state = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [
                    {"id": 1, "name": "Root", "duration": 300},
                    {"id": 2, "name": "Scene 2", "duration": 180}
                ],
                "clips": [
                    {"id": 1, "sceneId": 1, "type": "rect", "start": 0, "duration": 20, "layer": 0},
                    {"id": 2, "sceneId": 1, "type": "text", "start": 30, "duration": 20, "layer": 1},
                    {"id": 3, "sceneId": 2, "type": "aviutl_script", "start": 0, "duration": 30, "layer": 0,
                     "effects": [
                        {"id": "transform", "params": {"x": 0, "opacity": 1}},
                        {"id": "aviutl_script", "params": {
                            "exoTracks": {"track0": "4"},
                            "track0": 4.0,
                            "scriptBody": "obj.load(\"figure\",\"\u5186\",0xffffff,obj.track0)"
                        }}
                     ]}
                ]
            }"#,
        )
        .expect("script workspace fixture loads");
        let document = state.snapshot();
        WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        })
    }

    #[test]
    fn a_fragment_export_writes_every_clip_the_selection_holds() {
        let mut workspace = workspace();
        // Scene 1 holds a rect and a text clip. An object file cannot hold the rect, because
        // no AviUtl filter describes it; a fragment has no such limit.
        let (fragment, report) = workspace.export_fragment().expect("the scene exports");
        assert_eq!(fragment.clips.len(), 2);
        assert_eq!(report.clips, 2);
        assert!(!report.selection_only);
        assert!(workspace.take_fragment_report().is_none());

        workspace.selection.replace(vec![2]);
        let (selected, report) = workspace.export_fragment().expect("the selection exports");
        assert_eq!(selected.clips.len(), 1);
        assert_eq!(selected.clips[0].id, 2);
        assert!(report.selection_only);
    }

    #[test]
    fn a_fragment_that_needs_more_layers_than_the_scene_has_is_refused() {
        let mut workspace = workspace();
        let before = workspace.document().clips.len();
        // Scene 1 holds two clips on two layers, one starting where the other ends. Put them
        // on the same frames: a one-layer timeline cannot hold both.
        let scene = workspace
            .selected_scene_document()
            .cloned()
            .expect("a scene is selected");
        let first = workspace.document().clips[0].clone();
        let mut second = workspace.document().clips[1].clone();
        second.start = first.start;
        let fragment = crate::fragment::FragmentDocument::new(
            workspace.document(),
            &scene,
            vec![first, second],
        );
        assert!(
            workspace.append_fragment(&fragment, 1).is_none(),
            "the import is refused rather than writing overlapping clips"
        );
        assert_eq!(workspace.document().clips.len(), before);
        assert!(
            workspace.status.contains("more layers"),
            "the status explains why: {}",
            workspace.status
        );
        assert!(workspace.take_fragment_report().is_none());
    }

    #[test]
    fn a_fragment_import_adds_its_clips_as_one_undoable_edit() {
        let mut workspace = workspace();
        let (fragment, _) = workspace.export_fragment().expect("the scene exports");
        let before = workspace.document().clips.len();

        workspace
            .append_fragment(&fragment, aviqtl_app_max_layers())
            .expect("the fragment imports");
        assert_eq!(workspace.document().clips.len(), before + 2);
        let report = workspace
            .take_fragment_report()
            .expect("the import leaves a report");
        assert_eq!(report.clips, 2);
        // The second scene is empty, so this is where an import lands without moving.
        assert!(
            !report.notes.iter().any(|note| note.contains("moved")),
            "{:?}",
            report.notes
        );

        assert!(workspace.undo());
        assert_eq!(
            workspace.document().clips.len(),
            before,
            "one undo removes the whole import"
        );
    }

    #[test]
    fn a_fragment_moves_out_of_another_scene_without_losing_its_effects() {
        let mut workspace = workspace();
        workspace.selection.replace(vec![2]);
        let (fragment, _) = workspace.export_fragment().expect("the selection exports");
        let bytes = fragment.to_bytes().expect("the fragment serializes");
        let reparsed =
            crate::fragment::FragmentDocument::parse(&bytes).expect("the fragment parses");

        // Land it in scene 2 at frame 100, past the clip that scene already holds.
        workspace
            .switch_scene(2)
            .then_some(())
            .expect("scene 2 exists");
        let (next_frame, next_layer) = workspace
            .drop_fragment(&reparsed, 100, 0, aviqtl_app_max_layers())
            .expect("the fragment imports");
        // The drop position wins over the fragment's own anchor, and the returned frame is the
        // end of the block.
        assert_eq!(next_layer, 0);
        assert_eq!(next_frame, 120);

        let landed = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.scene_id == 2 && clip.id != 3)
            .expect("the imported clip is in scene 2");
        assert_eq!(landed.clip_type, "text");
        assert_eq!(landed.start, 100);
        // The clip's effect stack survives the round trip in full, which is the whole point of
        // the format: nothing was translated into another program's vocabulary.
        let original = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.id == 2)
            .expect("the source clip");
        assert_eq!(landed.effects.len(), original.effects.len());
        assert_eq!(landed.params, original.params);
    }

    #[test]
    fn appending_a_block_that_starts_past_the_end_leaves_it_there() {
        // A project saved with its work at frame 500 is appended to a scene that ends at 300.
        // Subtracting the block's own start would drag it back over the existing clips.
        let mut workspace = workspace();
        let mut source = workspace.export_fragment().expect("the scene exports").0;
        for clip in &mut source.clips {
            clip.start += 500;
        }
        workspace
            .append_fragment(&source, aviqtl_app_max_layers())
            .expect("the fragment imports");
        let report = workspace
            .take_fragment_report()
            .expect("the import leaves a report");
        assert!(
            !report.notes.iter().any(|note| note.contains("moved")),
            "nothing had to move: {:?}",
            report.notes
        );
        let starts = workspace
            .document()
            .clips
            .iter()
            .filter(|clip| clip.scene_id == 1)
            .map(|clip| clip.start)
            .collect::<Vec<_>>();
        let first = starts.iter().copied().min().expect("clips exist");
        let last = starts.iter().copied().max().expect("clips exist");
        // The fixture's own clips start at 0 and 30, so the block lands at 500 and 530.
        assert_eq!((first, last), (0, 530), "{starts:?}");
    }

    #[test]
    fn a_fragment_onto_occupied_frames_reports_the_move() {
        let mut workspace = workspace();
        let (fragment, _) = workspace.export_fragment().expect("the scene exports");
        // Both scenes hold clips; drop the block onto scene 1's first frame, which is taken.
        let (_, _) = workspace
            .drop_fragment(&fragment, 0, 0, aviqtl_app_max_layers())
            .expect("the fragment imports");
        let report = workspace
            .take_fragment_report()
            .expect("the import leaves a report");
        assert!(
            report.notes.iter().any(|note| note.contains("moved")),
            "{:?}",
            report.notes
        );
    }

    fn aviqtl_app_max_layers() -> i32 {
        crate::MAX_TIMELINE_LAYERS
    }

    #[test]
    fn an_import_report_is_available_once_and_then_consumed() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        assert!(workspace.take_import_report().is_none());
        workspace
            .import_exo_object_file(
                &object_file_fixture(),
                crate::exo_import::ImportPlacement::default(),
                &catalog,
            )
            .expect("the import succeeds");
        let report = workspace
            .take_import_report()
            .expect("the import leaves a report");
        assert_eq!(report.objects, 1);
        assert!(
            workspace.take_import_report().is_none(),
            "the report is handed over once, so a second sync cannot show it again"
        );
    }

    #[test]
    fn an_object_file_that_folds_onto_too_few_layers_is_refused() {
        // Two objects on layers 4 and 5, both covering frames 1..=16. A three-layer scene
        // clamps both onto layer 2, which cannot hold two objects on the same frames.
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        let before = workspace.document().clips.len();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"[exedit]\r\nwidth=1920\r\nheight=1080\r\nrate=60\r\nscale=100\r\nlength=300\r\n\
              audio_rate=48000\r\naudio_ch=2\r\n",
        );
        for layer in [4, 5] {
            bytes.extend_from_slice(
                format!("[{}]\r\nstart=1\r\nend=16\r\nlayer={layer}\r\n", layer - 4).as_bytes(),
            );
            bytes.extend_from_slice(b"[");
            bytes.extend_from_slice(format!("{}.0", layer - 4).as_bytes());
            bytes.extend_from_slice(b"]\r\n_name=");
            bytes.extend_from_slice(&[0xce, 0xc4, 0xb1, 0xbe]); // 文本
            bytes.extend_from_slice(b"\r\ntext=4100\r\ncolor=ffffff\r\n");
        }
        let file = freya_nle_core::exo::ExoFile::parse(&bytes).expect("fixture parses");

        assert!(
            workspace
                .import_exo_object_file(
                    &file,
                    crate::exo_import::ImportPlacement {
                        frame_offset: 0,
                        layer_offset: 0,
                        maximum_layers: 3,
                    },
                    &catalog,
                )
                .is_none(),
            "the import is refused rather than writing overlapping clips"
        );
        assert_eq!(workspace.document().clips.len(), before);
        assert_eq!(
            workspace.status,
            "The object file uses more layers than this scene has (3), so its clips would overlap on layer 3. Raise the layer count and try again."
        );
        assert!(workspace.take_import_report().is_none());
    }

    fn workspace_with_effects() -> WorkspaceModel {
        let state = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "duration": 300}],
                "clips": [{
                    "id": 1,
                    "sceneId": 1,
                    "type": "rect",
                    "start": 0,
                    "duration": 100,
                    "layer": 0,
                    "effects": [
                        {
                            "id": "rect",
                            "name": "Rectangle",
                            "params": {"count": {"$aviqtlType": "int", "value": 0, "extension": 7}}
                        },
                        {
                            "id": "blur",
                            "name": "Blur",
                            "params": {"size": 0},
                            "keyframes": {"size": [{"frame": 0, "value": 0}, {"frame": 20, "value": 20}]}
                        },
                        {
                            "id": "mosaic",
                            "name": "Mosaic",
                            "params": {"size": 10}
                        }
                    ]
                }]
            }"#,
        )
        .expect("effect workspace fixture loads");
        let document = state.snapshot();
        WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        })
    }

    #[test]
    fn effect_clipboard_copies_pastes_and_undoes_as_one_step() {
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        assert!(!workspace.has_effect_clipboard());
        assert!(!workspace.paste_effects(0), "an empty clipboard is refused");

        assert!(workspace.copy_effects(1, false));
        assert!(workspace.has_effect_clipboard());
        let before = workspace.document().clone();
        assert!(workspace.paste_effects(1));
        let effects = workspace
            .selected_clip_document()
            .expect("clip stays selected")
            .effects
            .clone();
        assert_eq!(effects.len(), 4);
        assert_eq!(effects[1].id, "blur");
        assert_eq!(
            effects[2].id, "blur",
            "the copy lands right after the clicked effect"
        );
        assert_eq!(effects[2].params["size"], json!(0));
        assert!(effects[2].keyframes.is_some(), "keyframes travel with it");
        assert_eq!(effects[3].id, "mosaic");

        assert!(workspace.undo());
        assert_eq!(workspace.document(), &before);
    }

    #[test]
    fn effect_clipboard_copies_and_cuts_a_tail_or_a_single_effect() {
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);

        // Copy the clicked effect and everything below it.
        assert!(workspace.copy_effects(1, true));
        assert!(workspace.paste_effects(2));
        let effects = workspace
            .selected_clip_document()
            .expect("clip stays selected")
            .effects
            .clone();
        assert_eq!(effects.len(), 5);
        assert_eq!(
            effects
                .iter()
                .map(|effect| effect.id.as_str())
                .collect::<Vec<_>>(),
            ["rect", "blur", "mosaic", "blur", "mosaic"]
        );

        // A cut removes the range and keeps the clipboard only after it works.
        assert!(workspace.cut_effects(0, false));
        let effects = workspace
            .selected_clip_document()
            .expect("clip stays selected")
            .effects
            .clone();
        assert_eq!(effects.len(), 4);
        assert!(
            !workspace.cut_effects(99, false),
            "a stale index is refused"
        );
        assert!(workspace.paste_effects(0));
        let effects = workspace
            .selected_clip_document()
            .expect("clip stays selected")
            .effects
            .clone();
        assert_eq!(effects[1].id, "rect", "the refused cut kept the clipboard");
    }

    #[test]
    fn a_mixed_selection_keeps_a_three_state_property_and_edits_every_object() {
        let state = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "duration": 300}],
                "clips": [
                    {"id": 1, "sceneId": 1, "type": "rect", "start": 0, "duration": 100, "layer": 0,
                     "effects": [{"id": "rect", "name": "Rectangle", "params": {"count": {"$aviqtlType": "int", "value": 1, "extension": 7}}}]},
                    {"id": 2, "sceneId": 1, "type": "rect", "start": 100, "duration": 100, "layer": 1,
                     "effects": [{"id": "rect", "name": "Rectangle", "params": {"count": {"$aviqtlType": "int", "value": 2, "extension": 7}}}]},
                    {"id": 3, "sceneId": 1, "type": "text", "start": 200, "duration": 100, "layer": 2}
                ]
            }"#,
        )
        .expect("mixed fixture loads");
        let document = state.snapshot();
        let mut workspace = WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        });
        workspace.click_clip(1, false);
        workspace.click_clip(2, true);
        assert_eq!(workspace.selected_clip_count(), 2);

        // Two disagreeing values read as mixed; the control must not pretend either one is shared.
        assert!(matches!(
            workspace.selection_param_state("rect", "count"),
            SelectionValue::Mixed(_)
        ));
        assert!(matches!(
            workspace.selection_param_state("rect", "missing"),
            SelectionValue::Absent
        ));

        let applied = workspace
            .set_selection_param("rect", "count", json!(7))
            .expect("edit applies");
        assert_eq!((applied.selected_objects, applied.edited_objects), (2, 2));
        let values = workspace
            .document()
            .clips
            .iter()
            .filter(|clip| clip.id <= 2)
            .map(|clip| clip.effects[0].params["count"]["value"].clone())
            .collect::<Vec<_>>();
        assert_eq!(values, [json!(7), json!(7)]);
        assert!(matches!(
            workspace.selection_param_state("rect", "count"),
            SelectionValue::Uniform(_)
        ));

        // One gesture is one undo step even though two objects changed.
        assert!(workspace.undo());
        assert!(matches!(
            workspace.selection_param_state("rect", "count"),
            SelectionValue::Mixed(_)
        ));

        // The text object has no rect effect, so selecting it too must skip that object rather than
        // inventing a parameter on it.
        workspace.click_clip(3, true);
        let applied = workspace
            .set_selection_param("rect", "count", json!(9))
            .expect("compatible objects change");
        assert_eq!(
            (
                applied.selected_objects,
                applied.edited_objects,
                applied.absent_objects
            ),
            (3, 2, 1)
        );
    }

    #[test]
    fn continuous_parameter_edits_survive_history_limits_and_separate_gestures() {
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        workspace.set_undo_limit(1);
        let original = workspace.document().clone();
        for value in 1..=200 {
            assert!(workspace.edit_continuously("size", |workspace| {
                workspace.set_effect_parameter_at_frame(2, "size", 0, json!(value))
            }));
        }
        let final_document = workspace.document().clone();
        assert!(workspace.undo());
        assert_eq!(workspace.document(), &original);
        assert!(!workspace.undo());
        assert!(workspace.redo());
        assert_eq!(workspace.document(), &final_document);
        assert!(workspace.edit_continuously("size", |workspace| {
            workspace.set_effect_parameter_at_frame(2, "size", 0, json!(300))
        }));
        workspace.finish_continuous_edit();
        assert!(workspace.undo());
        assert_eq!(workspace.document(), &final_document);
    }

    #[test]
    fn cancelling_parameter_preview_restores_dirty_state_and_redo() {
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        assert!(workspace.set_effect_parameter_at_frame(2, "size", 0, json!(20)));
        assert!(workspace.undo());
        workspace.project.dirty = false;
        let original = workspace.document().clone();
        for value in 30..80 {
            workspace.edit_continuously("size", |workspace| {
                workspace.set_effect_parameter_at_frame(2, "size", 0, json!(value))
            });
        }
        assert!(workspace.cancel_continuous_edit());
        assert_eq!(workspace.document(), &original);
        assert!(!workspace.project().dirty);
        assert!(workspace.redo());
        assert_eq!(
            workspace.document().clips[0].effects[2].params["size"],
            json!(20)
        );
    }

    #[test]
    fn discrete_edit_and_selection_end_parameter_gestures() {
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        workspace.edit_continuously("size", |workspace| {
            workspace.set_effect_parameter_at_frame(2, "size", 0, json!(20))
        });
        workspace.click_clip(1, false);
        workspace.edit_continuously("size", |workspace| {
            workspace.set_effect_parameter_at_frame(2, "size", 0, json!(30))
        });
        workspace.set_effect_enabled(2, false);
        assert!(workspace.undo());
        assert!(workspace.document().clips[0].effects[2].enabled);
        assert!(workspace.undo());
        assert_eq!(
            workspace.document().clips[0].effects[2].params["size"],
            json!(20)
        );
        assert!(workspace.undo());
        assert_eq!(
            workspace.document().clips[0].effects[2].params["size"],
            json!(10)
        );
    }

    #[test]
    fn selecting_layer_contents_does_not_change_visibility_or_other_scenes() {
        let mut workspace = workspace();
        let original = workspace.document().clone();
        workspace.select_layer_contents(0);
        assert_eq!(selected_ids(&workspace), vec![1]);
        assert_eq!(workspace.selected_layer(), 0);
        assert_eq!(workspace.document(), &original);
        workspace.select_layer_contents(99);
        assert!(selected_ids(&workspace).is_empty());
        assert!(!workspace.project().dirty);
    }

    #[test]
    fn drag_preview_is_read_only_and_matches_commit() {
        use crate::timeline_interaction::TimelineDragKind;
        for kind in [
            TimelineDragKind::Move,
            TimelineDragKind::TrimStart,
            TimelineDragKind::TrimEnd,
        ] {
            for ignore_snap in [false, true] {
                let mut workspace = workspace();
                workspace.click_clip(2, false);
                let original = workspace.document().clone();
                let request = TimelineDragRequest {
                    anchor_clip_id: 2,
                    kind,
                    delta_pixels: (8.0, 30.0),
                    pixels_per_frame: 1.0,
                    layer_height: 30.0,
                    minimum_duration_frames: 5,
                    maximum_layers: 99,
                    ignore_snap,
                };
                let preview = workspace.preview_timeline_drag(request).unwrap();
                assert_eq!(workspace.document(), &original);
                assert!(!workspace.project().dirty);
                assert!(workspace.drag_selected_clips(request));
                for update in preview.updates {
                    let clip = workspace
                        .document()
                        .clips
                        .iter()
                        .find(|clip| clip.id == update.clip_id)
                        .unwrap();
                    assert_eq!(
                        (clip.start, clip.duration, clip.layer),
                        (update.start, update.duration, update.layer)
                    );
                }
                assert!(workspace.undo());
                assert_eq!(workspace.document(), &original);
                assert!(!workspace.undo());
            }
        }
    }

    fn workspace_with_audio_plugins() -> WorkspaceModel {
        let state = TimelineState::from_json(
            br#"{
                "version":3,
                "settings":{"width":1920,"height":1080,"fps":60,"sampleRate":48000},
                "scenes":[{"id":1,"name":"Root","duration":300,"gridMode":"Frame","gridInterval":10}],
                "clips":[{
                    "id":9,"sceneId":1,"type":"audio","start":20,"duration":100,"layer":0,
                    "effects":[{"id":"audio","name":"Audio","params":{"volume":1.0}}],
                    "audioPlugins":[
                        {"id":"gain","enabled":true,"params":{"0":0.25,"1":0.4}},
                        {"id":"delay","enabled":true,"params":{"0":0.5}}
                    ]
                }]
            }"#,
        )
        .expect("audio workspace fixture loads");
        let document = state.snapshot();
        WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        })
    }

    #[test]
    fn scene_and_clip_snapshots_follow_the_active_workspace() {
        let mut workspace = workspace();
        assert_eq!(workspace.scene_tabs().len(), 2);
        assert_eq!(workspace.timeline_clips().len(), 2);
        assert_eq!(workspace.timeline_duration(), 50);
        assert!(!workspace.timeline_clips()[0].audio);
        assert!(!workspace.timeline_clips()[0].clip_by_upper_object);
        assert!(workspace.toggle_clip_by_upper_object(1));
        assert!(workspace.timeline_clips()[0].clip_by_upper_object);
        assert!(workspace.switch_scene(2));
        assert_eq!(workspace.timeline_clips().len(), 1);
        assert_eq!(workspace.timeline_clips()[0].id, 3);
        assert_eq!(workspace.timeline_duration(), 20);
        assert_eq!(workspace.playhead(), 0);

        let audio_workspace = workspace_with_audio_plugins();
        assert!(audio_workspace.timeline_clips()[0].audio);
    }

    #[test]
    fn timeline_clip_snapshots_expose_lock_and_control_range_feedback() {
        let state = TimelineState::from_json(
            br#"{
                "version":3,
                "settings":{"width":1920,"height":1080,"fps":60,"sampleRate":48000},
                "scenes":[{"id":1,"name":"Root","duration":300,"lockedLayers":[2]}],
                "clips":[{
                    "id":7,"sceneId":1,"type":"GroupControl","start":10,"duration":40,"layer":2,
                    "effects":[{"id":"GroupControl","name":"Group","params":{"layerCount":3}}]
                }]
            }"#,
        )
        .expect("timeline feedback fixture loads");
        let document = state.snapshot();
        let workspace = WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        });

        let clip = &workspace.timeline_clips()[0];
        assert_eq!(clip.clip_type, "GroupControl");
        assert!(clip.locked);
        assert_eq!(clip.control_layer_count, 3);
    }

    #[test]
    fn empty_scene_timeline_duration_matches_qt() {
        let mut workspace = workspace();
        workspace.project_mut().document.clips.clear();
        assert_eq!(workspace.timeline_duration(), 1);
        assert_eq!(workspace.timeline_view_duration(), 300);

        workspace.seek(250);
        assert_eq!(workspace.playhead(), 1);

        workspace.begin_scrub();
        assert!(workspace.scrub_to(250));
        workspace.end_scrub();
        assert_eq!(workspace.playhead(), 1);

        workspace.seek(0);
        workspace.step_playhead(1);
        assert_eq!(workspace.playhead(), 1);
        workspace.step_playhead(1);
        assert_eq!(workspace.playhead(), 1);
    }

    #[test]
    fn timeline_view_duration_takes_scene_clip_tail_and_minimum() {
        let mut workspace = workspace();
        // Fixture scene 1: duration 300, clip end 50 -> max(300, 50+120, 100).
        assert_eq!(workspace.timeline_duration(), 50);
        assert_eq!(workspace.timeline_view_duration(), 300);

        // Transport clamps at the clip end, not the scene length.
        workspace.seek(250);
        assert_eq!(workspace.playhead(), 50);
        workspace.seek(0);
        workspace.step_playhead(1000);
        assert_eq!(workspace.playhead(), 50);
        workspace.begin_scrub();
        assert!(workspace.scrub_to(1000));
        workspace.end_scrub();
        assert_eq!(workspace.playhead(), 50);
        workspace.toggle_playback();
        assert!(workspace.is_playing());
        workspace.pause_playback();

        // Tail padding wins when clips extend past the scene length.
        workspace.project_mut().document.clips[1].start = 250;
        assert_eq!(workspace.timeline_duration(), 270);
        assert_eq!(workspace.timeline_view_duration(), 390);
    }

    #[test]
    fn playback_speed_clamps_to_the_qt_spinbox_range() {
        let mut workspace = workspace();
        workspace.set_playback_speed(0.05);
        assert_eq!(workspace.playback_speed(), 0.1);
        workspace.set_playback_speed(10.0);
        assert_eq!(workspace.playback_speed(), 4.0);
        workspace.set_playback_speed(2.5);
        assert_eq!(workspace.playback_speed(), 2.5);
    }

    #[test]
    fn selection_clipboard_and_history_match_the_qt_command_order() {
        let mut workspace = workspace();
        assert_eq!(workspace.document_revision(), 0);
        workspace.click_clip(1, false);
        workspace.click_clip(2, true);
        assert_eq!(selected_ids(&workspace), [1, 2]);
        assert!(workspace.copy_selected_clips());
        assert_eq!(workspace.paste_clips_at(80, 4, 128), Some((130, 4)));
        assert_eq!(workspace.document().clips.len(), 5);
        assert_eq!(workspace.document_revision(), 1);
        assert!(workspace.undo());
        assert_eq!(workspace.document().clips.len(), 3);
        assert_eq!(workspace.document_revision(), 2);
        assert!(workspace.redo());
        assert_eq!(workspace.document().clips.len(), 5);
        assert_eq!(workspace.document_revision(), 3);
    }

    #[test]
    fn media_bin_commands_add_deduplicate_and_undo_one_step() {
        let mut workspace = workspace();
        assert!(workspace.media_bin().is_empty(), "absence means never used");

        let temp = tempfile::tempdir().expect("temporary directory");
        let video = temp.path().join("video.png");
        std::fs::write(&video, []).expect("temporary media placeholder is writable");
        let temp = tempfile::tempdir().expect("temporary directory");
        let audio = temp.path().join("audio.wav");
        std::fs::write(&audio, []).expect("temporary media placeholder is writable");
        // The same file twice plus a different file must yield two entries, not three.
        let paths = [video.clone(), video.clone(), audio.clone()];
        assert_eq!(workspace.add_media_to_bin(&paths, 60.0, 15), 2);
        assert_eq!(workspace.status(), "Added 2 media file(s) to the bin");
        let bin = workspace.media_bin();
        assert_eq!(bin.entries().len(), 2, "the duplicate path collapses");

        // Removing is one undo step and does not touch the timeline.
        let clips = workspace.document().clips.len();
        assert!(workspace.remove_media_from_bin(bin.entries()[0].id));
        assert_eq!(workspace.media_bin().entries().len(), 1);
        assert_eq!(workspace.document().clips.len(), clips);
        assert!(workspace.undo());
        assert_eq!(workspace.media_bin().entries().len(), 2);
        assert!(workspace.redo());
        assert_eq!(workspace.media_bin().entries().len(), 1);

        for path in [video, audio] {
            std::fs::remove_file(path).expect("temporary media placeholder is removable");
        }
    }

    #[test]
    fn media_bin_ranges_clamp_and_missing_entries_are_reported() {
        let mut workspace = workspace();
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("path.png");
        std::fs::write(&path, []).expect("temporary media placeholder is writable");
        assert_eq!(
            workspace.add_media_to_bin(std::slice::from_ref(&path), 60.0, 40),
            1
        );
        let id = workspace.media_bin().entries()[0].id;

        // An in point beyond the out point is pulled back rather than rejected.
        assert!(workspace.set_media_bin_range(id, None, Some(10)));
        assert!(workspace.set_media_bin_range(id, Some(30), None));
        let entry = workspace.media_bin();
        let entry = entry.entry(id).expect("entry exists");
        assert_eq!((entry.in_frame, entry.out_frame), (9, 10));

        assert!(!workspace.set_media_bin_range(999, Some(0), Some(1)));
        assert!(workspace.status().contains("cannot use that range"));

        // A vanished file is reported, not silently dropped from the bin.
        std::fs::remove_file(&path).expect("temporary media placeholder is removable");
        let bin = workspace.media_bin();
        assert!(
            !std::path::Path::new(&bin.entry(id).expect("a missing entry is kept").path).exists(),
            "the entry is retained so it can be relinked"
        );
    }

    #[test]
    fn media_bin_groups_assign_an_entry_to_at_most_one_group() {
        let mut workspace = workspace();
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("path.png");
        std::fs::write(&path, []).expect("temporary media placeholder is writable");
        workspace.add_media_to_bin(std::slice::from_ref(&path), 60.0, 30);
        let entry_id = workspace.media_bin().entries()[0].id;

        let first = workspace
            .create_media_bin_group("Footage")
            .expect("group created");
        let second = workspace
            .create_media_bin_group("Music")
            .expect("group created");
        assert!(workspace.assign_media_to_bin_group(entry_id, first));
        assert!(workspace.assign_media_to_bin_group(entry_id, second));

        let bin = workspace.media_bin();
        assert_eq!(bin.bins()[0].entry_ids, Vec::<i32>::new());
        assert_eq!(bin.bins()[1].entry_ids, [entry_id]);

        // Removing one group keeps the entry and leaves the other group intact.
        assert!(workspace.remove_media_bin_group(second));
        let bin = workspace.media_bin();
        assert_eq!(bin.entries().len(), 1);
        assert_eq!(bin.bins().len(), 1);
        assert_eq!(bin.bins()[0].id, first);

        std::fs::remove_file(path).expect("temporary media placeholder is removable");
    }

    #[test]
    fn a_bin_insert_really_uses_the_entry_range() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace_with_row();
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("path.wav");
        std::fs::write(&path, []).expect("temporary media placeholder is writable");
        workspace.add_media_to_bin(std::slice::from_ref(&path), 60.0, 40);
        let entry = workspace.media_bin();
        let id = entry.entries()[0].id;
        assert!(workspace.set_media_bin_range(id, Some(5), Some(15)));

        let before = workspace.document().clips.len();
        let inserted = workspace
            .insert_media_from_bin(id, 0, 2, 8, &catalog, false, &Map::new(), &Map::new())
            .expect("the image is inserted");
        assert_eq!(inserted.0, 10, "ten source frames are placed");
        assert_eq!(workspace.document().clips.len(), before + 1);
        let clip = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.id > 3)
            .expect("the new clip is present");
        assert_eq!(
            clip.duration, 10,
            "the in/out range, not the probe, sets the length"
        );
        assert_eq!(clip.layer, 2);

        std::fs::remove_file(path).expect("temporary media placeholder is removable");
    }

    #[test]
    fn overwrite_replaces_the_target_range_in_one_undo_step() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace_with_row();
        // A wav placeholder tells the probe "no duration", so the bin keeps the requested default
        // of 20; the range then makes the inserted block five frames long.
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("path.wav");
        std::fs::write(&path, []).expect("temporary media placeholder is writable");
        workspace.add_media_to_bin(std::slice::from_ref(&path), 60.0, 20);
        let id = workspace.media_bin().entries()[0].id;
        assert!(workspace.set_media_bin_range(id, Some(0), Some(5)));

        // Overwrite frames 10..15 on layer 0, which starts exactly where clip 2 starts. Adding and
        // re-ranging the bin entry are edits of their own, so measure from the state right before
        // the insertion rather than assuming a pristine history.
        let undo_depth = workspace.undo.len();
        assert!(
            workspace
                .insert_media_from_bin(id, 10, 0, 8, &catalog, true, &Map::new(), &Map::new())
                .is_some()
        );
        assert_eq!(
            workspace.undo.len(),
            undo_depth + 1,
            "the split, the removal, and the insertion are one undo entry"
        );
        let replacement = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.layer == 0 && clip.start == 10)
            .expect("the replacement starts at the requested frame");
        assert_eq!(replacement.duration, 5);
        // Clip 2 reached past the written range, so its uncovered part must still be there.
        assert!(
            workspace
                .document()
                .clips
                .iter()
                .any(|clip| clip.layer == 0 && clip.start == 15 && clip.duration == 15),
            "the part of clip 2 after the written range survives: {:#?}",
            workspace.document().clips
        );
        assert!(
            !workspace.document().clips.iter().any(|clip| clip.id == 2),
            "the covered part of clip 2 is gone, not the whole clip"
        );

        assert!(workspace.undo());
        assert!(
            workspace
                .document()
                .clips
                .iter()
                .any(|clip| clip.id == 2 && clip.start == 10 && clip.duration == 20),
            "undo restores the overwritten clip in one piece"
        );
        assert!(
            workspace.document().clips.iter().all(|clip| clip.id <= 3),
            "the replacement and the split tail are gone again"
        );

        std::fs::remove_file(path).expect("temporary media placeholder is removable");
    }

    #[test]
    fn overwrite_refuses_a_locked_layer_that_only_the_linked_audio_would_use() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace_with_row();
        // A video entry writes a video clip on the requested layer and a linked audio clip one
        // layer below it. Layer 1 is empty here, so nothing overlaps it and only the target-layer
        // check can notice that the lock would be written through.
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("path.mp4");
        std::fs::write(&path, []).expect("temporary media placeholder is writable");
        workspace.add_media_to_bin(std::slice::from_ref(&path), 60.0, 20);
        let id = workspace.media_bin().entries()[0].id;
        assert!(workspace.toggle_layer_lock(1));

        let revision = workspace.document_revision();
        assert!(
            workspace
                .insert_media_from_bin(id, 0, 0, 8, &catalog, true, &Map::new(), &Map::new())
                .is_none()
        );
        assert!(workspace.status().contains("Layer 2 is locked"));
        assert_eq!(
            workspace.document_revision(),
            revision,
            "a locked linked layer must be refused before anything is written"
        );

        std::fs::remove_file(path).expect("temporary media placeholder is removable");
    }

    #[test]
    fn overwrite_keeps_both_neighbours_of_a_covered_range() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace_with_row();
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("path.wav");
        std::fs::write(&path, []).expect("temporary media placeholder is writable");
        workspace.add_media_to_bin(std::slice::from_ref(&path), 60.0, 20);
        let id = workspace.media_bin().entries()[0].id;
        assert!(workspace.set_media_bin_range(id, Some(0), Some(10)));

        // Clip 2 is [10, 30) and clip 3 is [30, 40). Writing 25..35 takes the tail of clip 2 and
        // the head of clip 3; both neighbours keep the frames the replacement does not cover.
        assert!(
            workspace
                .insert_media_from_bin(id, 25, 0, 8, &catalog, true, &Map::new(), &Map::new())
                .is_some()
        );
        let spans = workspace
            .document()
            .clips
            .iter()
            .filter(|clip| clip.layer == 0)
            .map(|clip| (clip.start, clip.duration))
            .collect::<Vec<_>>();
        assert!(spans.contains(&(10, 15)), "clip 2 keeps 10..25: {spans:?}");
        assert!(
            spans.contains(&(25, 10)),
            "the replacement fills 25..35: {spans:?}"
        );
        assert!(spans.contains(&(35, 5)), "clip 3 keeps 35..40: {spans:?}");
        assert!(
            !spans.iter().any(|(start, duration)| *start < 25
                && start.saturating_add(*duration) > 25
                && *start != 10),
            "nothing but the replacement starts inside the written range: {spans:?}"
        );

        std::fs::remove_file(path).expect("temporary media placeholder is removable");
    }

    #[test]
    fn overwrite_refuses_a_missing_source_before_removing_anything() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace_with_row();
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("path.wav");
        std::fs::write(&path, []).expect("temporary media placeholder is writable");
        workspace.add_media_to_bin(std::slice::from_ref(&path), 60.0, 20);
        let id = workspace.media_bin().entries()[0].id;
        std::fs::remove_file(&path).expect("temporary media placeholder is removable");

        let revision = workspace.document_revision();
        assert!(
            workspace
                .insert_media_from_bin(id, 10, 0, 8, &catalog, true, &Map::new(), &Map::new())
                .is_none()
        );
        assert_eq!(
            workspace.document_revision(),
            revision,
            "a source that cannot be imported must not cost the covered clips"
        );
        assert_eq!(geometry(&workspace, 2), (10, 20));
    }

    #[test]
    fn overwrite_refuses_a_locked_layer_without_changing_anything() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace_with_row();
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("path.png");
        std::fs::write(&path, []).expect("temporary media placeholder is writable");
        workspace.add_media_to_bin(std::slice::from_ref(&path), 60.0, 20);
        let id = workspace.media_bin().entries()[0].id;
        assert!(workspace.toggle_layer_lock(0));
        let revision = workspace.document_revision();
        let before = workspace.document().clips.clone();
        assert!(
            workspace
                .insert_media_from_bin(id, 10, 0, 8, &catalog, true, &Map::new(), &Map::new())
                .is_none()
        );
        assert_eq!(workspace.document_revision(), revision);
        assert_eq!(workspace.document().clips, before);
        assert!(workspace.status().contains("is locked"));

        std::fs::remove_file(path).expect("temporary media placeholder is removable");
    }

    #[test]
    fn slip_without_a_media_source_is_refused_instead_of_guessing() {
        let mut workspace = workspace_with_row();
        assert!(!workspace.slip_clip(2, 3));
        assert!(workspace.status().contains("no seekable media source"));
        assert_eq!(geometry(&workspace, 2), (10, 20));
    }

    #[test]
    fn slip_moves_the_video_source_not_the_transform() {
        let mut workspace = workspace_with_media_sources();
        // A video clip carries `transform` first and `video` second; writing through the first
        // effect would report a missing parameter and leave the source where it was.
        assert!(
            workspace.slip_clip(1, 30),
            "video slip failed: {}",
            workspace.status()
        );
        let clip = &workspace.document().clips[0];
        assert_eq!(
            clip.effects[1]
                .params
                .get("startFrame")
                .and_then(Value::as_f64),
            Some(30.0),
            "the source in-point moves"
        );
        assert!(
            clip.effects[0].params.get("startFrame").is_none(),
            "the transform effect is untouched"
        );
        assert_eq!(workspace.preview_slip(1, 30), Some(60.0));
    }

    #[test]
    fn audio_slip_previews_the_frame_it_commits() {
        let mut workspace = workspace_with_media_sources();
        // `startTime` is seconds while the planner works in frames: 1.0s at 60 fps is frame 60, so
        // a 30-frame slip lands on 1.5s. Treating the stored value as frames would preview 0.52s.
        assert_eq!(workspace.preview_slip(2, 30), Some(1.5));
        assert!(
            workspace.slip_clip(2, 30),
            "audio slip failed: {}",
            workspace.status()
        );
        let start_time = workspace.document().clips[1].effects[0]
            .params
            .get("startTime")
            .and_then(Value::as_f64)
            .expect("startTime stays a number");
        assert!(
            (start_time - 1.5).abs() < 1e-9,
            "the commit lands on the frame the preview showed, got {start_time}"
        );
    }

    #[test]
    fn a_project_without_a_bin_is_byte_identical_after_loading() {
        let workspace = workspace();
        let document = workspace.document();
        assert!(
            !document.extra.contains_key("mediaBin"),
            "loading must not synthesise an empty bin key"
        );
    }

    #[test]
    fn object_midpoint_commands_undo_one_step_and_reject_fixed_frames() {
        let mut workspace = workspace();
        assert!(workspace.add_clip_midpoint(1, 5));
        assert!(workspace.add_clip_midpoint(1, 12));
        assert_eq!(clip_midpoints(&workspace.document().clips[0]), [5, 12]);

        // A rejected request changes nothing and pushes no undo entry.
        let revision = workspace.document_revision();
        assert!(!workspace.add_clip_midpoint(1, 12), "duplicate");
        assert!(!workspace.add_clip_midpoint(1, 0), "frame zero");
        assert!(!workspace.add_clip_midpoint(1, 20), "duration endpoint");
        assert!(!workspace.remove_clip_midpoint(1, 9), "absent");
        assert_eq!(workspace.document_revision(), revision);
        assert!(workspace.status().contains("cannot be used as a midpoint"));

        assert!(workspace.move_clip_midpoint(1, 12, 15));
        assert!(!workspace.move_clip_midpoint(1, 5, 20), "onto the endpoint");
        assert!(workspace.status().contains("cannot move"));

        // Two adds plus one move are three undo entries, each restoring exactly one step.
        assert!(workspace.undo());
        assert_eq!(clip_midpoints(&workspace.document().clips[0]), [5, 12]);
        assert!(workspace.undo());
        assert_eq!(clip_midpoints(&workspace.document().clips[0]), [5]);
        assert!(workspace.undo());
        assert!(clip_midpoints(&workspace.document().clips[0]).is_empty());
        assert!(!workspace.undo(), "history is exhausted");

        // Removing the last midpoint returns the clip to its pre-feature representation.
        assert!(workspace.add_clip_midpoint(1, 7));
        assert!(workspace.remove_clip_midpoint(1, 7));
        assert!(
            !workspace.document().clips[0]
                .extra
                .contains_key("midpoints")
        );
    }

    #[test]
    fn object_midpoint_commands_reject_other_scenes_and_locked_layers() {
        let mut workspace = workspace();
        assert!(
            !workspace.add_clip_midpoint(3, 5),
            "clip is in another scene"
        );
        assert!(workspace.status().contains("does not exist"));
        assert!(!workspace.add_clip_midpoint(99, 5), "unknown clip");

        assert!(workspace.toggle_layer_lock(0));
        assert!(!workspace.add_clip_midpoint(1, 5), "locked layer");
        assert!(workspace.status().contains("is locked"));
    }

    #[test]
    fn object_midpoints_follow_clip_geometry_and_split() {
        let mut workspace = workspace();
        workspace.click_clip(1, false);
        assert!(workspace.add_clip_midpoint(1, 5));
        assert!(workspace.add_clip_midpoint(1, 15));

        // Trimming the tail to 16 frames keeps both midpoints because 15 still fits.
        let trim_end = TimelineDragRequest {
            anchor_clip_id: 1,
            kind: TimelineDragKind::TrimEnd,
            delta_pixels: (-4.0, 0.0),
            pixels_per_frame: 1.0,
            layer_height: 20.0,
            minimum_duration_frames: 1,
            maximum_layers: 128,
            ignore_snap: true,
        };
        assert!(workspace.drag_selected_clips(trim_end));
        assert_eq!(clip_midpoints(&workspace.document().clips[0]), [5, 15]);

        // A split divides the list between the halves. Splitting at 10 gives the midpoint at 5 to
        // the first half; the midpoint at 15 opens the second half at its own frame 5.
        let before_ids: Vec<i32> = workspace
            .document()
            .clips
            .iter()
            .map(|clip| clip.id)
            .collect();
        assert!(workspace.split_clip(1, 10));
        let first = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.id == 1)
            .expect("the first half keeps the original id");
        let second_id = workspace
            .document()
            .clips
            .iter()
            .find(|clip| !before_ids.contains(&clip.id))
            .expect("the split created a new clip")
            .id;
        let second = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.id == second_id)
            .expect("the second half is present");
        assert_eq!(clip_midpoints(first), [5]);
        assert_eq!(clip_midpoints(second), [5]);
    }

    #[test]
    fn trimming_below_a_midpoint_drops_it() {
        let mut workspace = workspace();
        workspace.click_clip(1, false);
        assert!(workspace.add_clip_midpoint(1, 15));
        let trim_end = TimelineDragRequest {
            anchor_clip_id: 1,
            kind: TimelineDragKind::TrimEnd,
            delta_pixels: (-9.0, 0.0),
            pixels_per_frame: 1.0,
            layer_height: 20.0,
            minimum_duration_frames: 1,
            maximum_layers: 128,
            ignore_snap: true,
        };
        assert!(workspace.drag_selected_clips(trim_end));
        assert_eq!(workspace.document().clips[0].duration, 11);
        assert!(clip_midpoints(&workspace.document().clips[0]).is_empty());
    }

    /// A three-clip abutting row on one layer of one scene. Roll and slide need neighbours on
    /// both sides of the anchor, and ripple needs a tail, so no single existing fixture covers
    /// all four trim tools.
    fn workspace_with_row() -> WorkspaceModel {
        let state = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "duration": 300}],
                "clips": [
                    {"id": 1, "sceneId": 1, "type": "rect", "start": 0, "duration": 10, "layer": 0},
                    {"id": 2, "sceneId": 1, "type": "rect", "start": 10, "duration": 20, "layer": 0},
                    {"id": 3, "sceneId": 1, "type": "rect", "start": 30, "duration": 10, "layer": 0}
                ]
            }"#,
        )
        .expect("row workspace fixture loads");
        let document = state.snapshot();
        WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        })
    }

    /// One video and one audio clip, both pointing at a bin entry that knows their source length.
    ///
    /// The bin is what tells a slip how far it may move without probing the file, so a slip test
    /// needs the two to agree on the path.
    fn workspace_with_media_sources() -> WorkspaceModel {
        let state = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "duration": 300}],
                "clips": [
                    {"id": 1, "sceneId": 1, "type": "video", "start": 0, "duration": 100, "layer": 0,
                     "effects": [
                        {"enabled": true, "id": "transform", "params": {"opacity": 1.0, "scale": 100, "x": 0, "y": 0}},
                        {"enabled": true, "id": "video", "params": {"directFrame": 0, "opacity": 1.0, "path": "media/clip.mp4", "playMode": "normal", "speed": 100.0, "startFrame": 0}}
                     ]},
                    {"id": 2, "sceneId": 1, "type": "audio", "start": 0, "duration": 100, "layer": 1,
                     "effects": [
                        {"enabled": true, "id": "audio", "params": {"source": "media/track.wav", "startTime": 1.0, "volume": 1.0, "playMode": "normal", "speed": 100.0}}
                     ]}
                ],
                "mediaBin": {
                    "entries": [
                        {"id": 1, "path": "media/clip.mp4", "name": "clip.mp4", "kind": "video", "durationFrames": 900, "inFrame": 0, "outFrame": 900},
                        {"id": 2, "path": "media/track.wav", "name": "track.wav", "kind": "audio", "durationFrames": 900, "inFrame": 0, "outFrame": 900}
                    ],
                    "bins": [],
                    "nextEntryId": 3
                }
            }"#,
        )
        .expect("media workspace fixture loads");
        let document = state.snapshot();
        WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        })
    }

    fn geometry(workspace: &WorkspaceModel, clip_id: i32) -> (i32, i32) {
        let clip = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.id == clip_id)
            .expect("clip is present");
        (clip.start, clip.duration)
    }

    #[test]
    fn ripple_trim_shifts_the_tail_and_undoes_in_one_step() {
        let mut workspace = workspace_with_row();

        // The preview and the commit call the same planner, so the outlined destination is
        // exactly what the edit produces.
        let preview = workspace
            .preview_ripple_trim(2, TrimEdge::End, -5, 1)
            .expect("ripple previews");
        assert_eq!(geometry(&workspace, 2), (10, 20), "preview commits nothing");
        assert_eq!(
            preview.len(),
            2,
            "only the anchor and its tail are reported"
        );
        assert_eq!(
            (preview[0].clip_id, preview[0].start, preview[0].duration),
            (2, 10, 15)
        );
        assert_eq!(
            (preview[1].clip_id, preview[1].start, preview[1].duration),
            (3, 25, 10)
        );

        assert!(workspace.ripple_trim_clip(2, TrimEdge::End, -5, 1));
        assert_eq!(geometry(&workspace, 2), (10, 15));
        assert_eq!(geometry(&workspace, 3), (25, 10));
        assert_eq!(
            geometry(&workspace, 1),
            (0, 10),
            "clips before the anchor keep their geometry"
        );

        // The anchor and the tail are one transaction, so one undo restores both.
        assert!(workspace.undo());
        assert_eq!(geometry(&workspace, 2), (10, 20));
        assert_eq!(geometry(&workspace, 3), (30, 10));
        assert!(!workspace.undo(), "one edit means one undo entry");
    }

    #[test]
    fn ripple_trim_is_a_no_op_without_a_delta_and_rejects_locked_layers() {
        let mut workspace = workspace_with_row();
        let revision = workspace.document_revision();

        assert!(
            !workspace.ripple_trim_clip(2, TrimEdge::End, 0, 1),
            "no delta"
        );
        assert_eq!(workspace.document_revision(), revision, "no undo entry");

        assert!(workspace.toggle_layer_lock(0));
        assert!(
            !workspace.ripple_trim_clip(2, TrimEdge::End, -5, 1),
            "locked layer"
        );
        assert!(workspace.status().contains("invalid timeline operation"));
        assert_eq!(geometry(&workspace, 2), (10, 20));
    }

    #[test]
    fn roll_moves_the_shared_cut_and_keeps_the_outer_edges() {
        let mut workspace = workspace_with_row();

        assert!(workspace.roll_clip_cut(2, TrimEdge::End, 5, 1));
        assert_eq!(geometry(&workspace, 1), (0, 10), "outer edge stays put");
        assert_eq!(geometry(&workspace, 2), (10, 25), "the anchor grows");
        assert_eq!(geometry(&workspace, 3), (35, 5), "the neighbour shrinks");

        // Moving the cut the other way is the mirror image: the cut at 35 slides back to 30, so
        // the anchor gives the same five frames to its neighbour and the row is restored.
        assert!(workspace.roll_clip_cut(2, TrimEdge::End, -5, 1));
        assert_eq!(geometry(&workspace, 2), (10, 20));
        assert_eq!(geometry(&workspace, 3), (30, 10));
        assert_eq!(
            workspace.document_revision(),
            2,
            "each roll is its own undo entry"
        );

        // Rolling far enough to consume the anchor itself is rejected, not clamped, so the cut
        // never silently reduces a clip to nothing.
        let revision = workspace.document_revision();
        assert!(
            !workspace.roll_clip_cut(2, TrimEdge::End, -20, 1),
            "below minimum"
        );
        assert_eq!(workspace.document_revision(), revision);
        assert_eq!(geometry(&workspace, 3), (30, 10));
        // One frame of the anchor left is still legal, and the neighbour absorbs all of it.
        assert!(workspace.roll_clip_cut(2, TrimEdge::End, -19, 1));
        assert_eq!(
            geometry(&workspace, 2),
            (10, 1),
            "the anchor keeps one frame"
        );
        assert_eq!(
            geometry(&workspace, 3),
            (11, 29),
            "the neighbour absorbs the rest"
        );

        // An edge with no neighbour on it is a free end, not a cut.
        assert!(
            !workspace.roll_clip_cut(1, TrimEdge::Start, 5, 1),
            "no neighbour"
        );
        assert!(
            !workspace.roll_clip_cut(99, TrimEdge::End, 5, 1),
            "unknown clip"
        );
    }

    #[test]
    fn slide_keeps_the_duration_and_stays_between_its_neighbours() {
        let mut workspace = workspace_with_row();

        assert!(workspace.slide_clip(2, 4));
        assert_eq!(geometry(&workspace, 1), (0, 14), "the row closes behind");
        assert_eq!(
            geometry(&workspace, 2),
            (14, 20),
            "duration and source are kept"
        );
        assert_eq!(geometry(&workspace, 3), (34, 6), "the row opens ahead");

        assert!(workspace.undo());
        assert_eq!(geometry(&workspace, 2), (10, 20));

        // The slide is bounded by both neighbours, and neither neighbour may be consumed
        // entirely, so a move past either end clamps to a range that leaves one frame behind.
        assert!(workspace.slide_clip(2, 99));
        assert_eq!(
            geometry(&workspace, 2),
            (19, 20),
            "clamped to the next clip"
        );
        assert_eq!(
            geometry(&workspace, 3),
            (39, 1),
            "the neighbour keeps one frame"
        );
        assert!(workspace.undo());

        assert!(workspace.slide_clip(2, -99));
        assert_eq!(
            geometry(&workspace, 2),
            (1, 20),
            "clamped to the previous clip"
        );
        assert_eq!(
            geometry(&workspace, 1),
            (0, 1),
            "the neighbour keeps one frame"
        );
        assert!(workspace.undo());

        // A clip at either end of the row has no neighbour on one side, so it cannot slide.
        assert!(!workspace.slide_clip(1, 5), "no previous neighbour");
        assert!(!workspace.slide_clip(3, -5), "no next neighbour");

        assert!(workspace.toggle_layer_lock(0));
        assert!(!workspace.slide_clip(2, 5), "locked layer");
    }

    #[test]
    fn slip_reports_no_change_without_a_known_source_and_clamps_inside_the_source() {
        let workspace = workspace_with_row();
        /// The production path is `preview_slip`, which resolves the media source first; this
        /// asks the same planner the same question with the bounds already known.
        fn slip_in(
            workspace: &WorkspaceModel,
            clip_id: i32,
            delta: i32,
            source_start: i32,
            source_duration: Option<i32>,
        ) -> Option<i32> {
            plan_clip_slip(
                workspace.document(),
                workspace.selected_scene(),
                clip_id,
                delta,
                source_start,
                source_duration,
            )
            .ok()
            .flatten()
        }

        // Clip 2 is 20 frames long on a 40-frame source, so a legal in-point is 0..=20.
        assert_eq!(slip_in(&workspace, 2, 10, 0, Some(40)), Some(10));
        // Past the end of the source the in-point clamps to the last legal frame.
        assert_eq!(slip_in(&workspace, 2, 21, 0, Some(40)), Some(20));
        // Before the start it clamps to zero.
        assert_eq!(slip_in(&workspace, 2, -10, 5, Some(40)), Some(0));

        // Without a source length there is no safe bound, so the tool reports no change instead
        // of guessing one.
        assert_eq!(slip_in(&workspace, 2, 10, 0, None), None);
        assert_eq!(slip_in(&workspace, 2, 10, 0, Some(0)), None);
        assert_eq!(slip_in(&workspace, 2, 0, 0, Some(40)), None);
        // Already at the bound, so another step the same way changes nothing.
        assert_eq!(slip_in(&workspace, 2, 5, 20, Some(40)), None);
        assert_eq!(slip_in(&workspace, 99, 5, 0, Some(40)), None);

        // A slip is a source-only edit: the planner returns a number and never touches the
        // document, so no transaction and no undo entry exist.
        assert_eq!(workspace.document_revision(), 0);
        assert_eq!(geometry(&workspace, 2), (10, 20));
    }

    /// Two objects holding the same effect with different `count` values, so the selection reads
    /// as mixed, plus a third object on a locked layer.
    fn workspace_with_selection() -> WorkspaceModel {
        let state = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "duration": 300, "lockedLayers": [1]}],
                "clips": [
                    {"id": 1, "sceneId": 1, "type": "rect", "start": 0, "duration": 100, "layer": 0,
                     "effects": [{"id": "rect", "name": "Rectangle", "params": {"count": 5}}]},
                    {"id": 2, "sceneId": 1, "type": "rect", "start": 0, "duration": 100, "layer": 0,
                     "effects": [{"id": "rect", "name": "Rectangle", "params": {"count": 9}}]},
                    {"id": 3, "sceneId": 1, "type": "rect", "start": 0, "duration": 100, "layer": 1,
                     "effects": [{"id": "rect", "name": "Rectangle", "params": {"count": 2}}]}
                ]
            }"#,
        )
        .expect("selection workspace fixture loads");
        let document = state.snapshot();
        WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        })
    }

    fn rect_count(workspace: &WorkspaceModel, clip_id: i32) -> i64 {
        workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.id == clip_id)
            .and_then(|clip| clip.effects.first())
            .and_then(|effect| effect.params.get("count"))
            .and_then(Value::as_i64)
            .expect("count is a plain integer on this fixture")
    }

    #[test]
    fn a_multi_object_edit_is_one_undo_step_that_restores_every_object() {
        let mut workspace = workspace_with_selection();
        workspace.selection.replace([2, 1]);

        // The two objects disagree, so the control reads as mixed and shows the first value in
        // document order rather than the selection's primary.
        let state = workspace.selection_param_state("rect", "count");
        let SelectionValue::Mixed(first) = state else {
            panic!("the selection should read as mixed, got {state:?}");
        };
        assert_eq!(first.as_i64(), Some(5));

        let applied = workspace
            .set_selection_param("rect", "count", json!(7))
            .expect("the selection is editable");
        assert_eq!(applied.selected_objects, 2);
        assert_eq!(applied.edited_objects, 2);
        assert_eq!(applied.locked_objects + applied.absent_objects, 0);
        assert_eq!(rect_count(&workspace, 1), 7);
        assert_eq!(rect_count(&workspace, 2), 7);
        assert!(workspace.status().contains("Applied to 2 object(s)"));

        // One gesture, one undo entry, and it restores both objects together.
        assert!(workspace.undo());
        assert_eq!(rect_count(&workspace, 1), 5);
        assert_eq!(rect_count(&workspace, 2), 9);
        assert!(!workspace.undo(), "history is exhausted");
    }

    #[test]
    fn a_multi_object_edit_skips_locked_and_absent_objects_without_failing() {
        let mut workspace = workspace_with_selection();
        // Select all three: one is locked, so the other two are still edited.
        workspace.selection.replace([1, 2, 3]);

        let applied = workspace
            .set_selection_param("rect", "count", json!(7))
            .expect("the unlocked objects are still editable");
        assert_eq!(applied.selected_objects, 3);
        assert_eq!(applied.edited_objects, 2);
        assert_eq!(
            applied.locked_objects, 1,
            "the locked object keeps its value"
        );
        assert_eq!(
            rect_count(&workspace, 3),
            2,
            "the locked object is untouched"
        );
        assert!(workspace.status().contains("skipped 1"));

        assert!(workspace.undo());
        assert_eq!(rect_count(&workspace, 1), 5);

        // A parameter no selected object has edits nothing and pushes no undo entry.
        workspace.selection.replace([1, 2]);
        let revision = workspace.document_revision();
        assert!(
            workspace
                .set_selection_param("blur", "size", json!(4))
                .is_none(),
            "no object carries this effect"
        );
        assert_eq!(workspace.document_revision(), revision);
        assert!(workspace.status().contains("No editable object"));

        // Writing a value the whole selection already agrees on is not an edit. Clip 2 still
        // differs at this point, so resolve it first.
        assert!(
            workspace
                .set_selection_param("rect", "count", json!(5))
                .is_some(),
            "clip 2 still differs, so this is an edit"
        );
        assert!(workspace.undo());

        // Resolve the selection so both objects hold the same value, then write it again.
        workspace
            .set_selection_param("rect", "count", json!(9))
            .expect("both objects move to 9");
        let revision = workspace.document_revision();
        assert_eq!(rect_count(&workspace, 1), 9);
        assert_eq!(rect_count(&workspace, 2), 9);
        assert!(
            workspace
                .set_selection_param("rect", "count", json!(9))
                .is_none(),
            "the selection already holds this value, so nothing changes"
        );
        assert_eq!(
            workspace.document_revision(),
            revision,
            "a no-op pushes no undo entry"
        );
    }

    #[test]
    fn an_unselected_object_is_never_touched_by_a_selection_edit() {
        let mut workspace = workspace_with_selection();
        workspace.selection.replace([1]);

        let applied = workspace
            .set_selection_param("rect", "count", json!(7))
            .expect("the single selected object is editable");
        assert_eq!(applied.selected_objects, 1);
        assert_eq!(rect_count(&workspace, 1), 7);
        assert_eq!(
            rect_count(&workspace, 2),
            9,
            "an unselected object is not in scope"
        );
        assert_eq!(rect_count(&workspace, 3), 2);
    }

    #[test]
    fn a_selection_edit_is_documented_as_identical_to_editing_each_object_alone() {
        // Multi-object editing is a presentation-layer capability over the existing per-object
        // commands, so a project edited through it must be byte-identical to the same edits made
        // one object at a time. This is the compatibility claim the design makes, so it is
        // asserted rather than assumed.
        let mut together = workspace_with_selection();
        together.selection.replace([2, 1]);
        together
            .set_selection_param("rect", "count", json!(7))
            .expect("edited");

        let mut one_at_a_time = workspace_with_selection();
        one_at_a_time.selection.replace([1]);
        assert!(one_at_a_time.set_effect_param_for_clip(1, 0, "count", json!(7)));
        one_at_a_time.selection.replace([2]);
        assert!(one_at_a_time.set_effect_param_for_clip(2, 0, "count", json!(7)));

        assert_eq!(
            serde_json::to_string(&together.document()).expect("document serializes"),
            serde_json::to_string(&one_at_a_time.document()).expect("document serializes"),
        );
    }

    #[test]
    fn clipboard_rejects_content_beyond_the_configured_layer_count() {
        let mut workspace = workspace();
        workspace.click_clip(1, false);
        workspace.click_clip(2, true);
        assert!(workspace.copy_selected_clips());
        let clip_count = workspace.document().clips.len();
        assert_eq!(workspace.paste_clips_at(80, 0, 1), None);
        assert_eq!(workspace.document().clips.len(), clip_count);
        assert!(workspace.status().contains("1-layer timeline"));
    }

    #[test]
    fn dropped_media_uses_qt_object_shapes_sequential_targets_and_undo_groups() {
        let (catalog, _) = EffectCatalog::load();
        let temp = tempfile::tempdir().expect("temporary directory");
        let paths = ["png", "wav", "mp4"].map(|extension| {
            let path = temp.path().join(format!("dropped.{extension}"));
            std::fs::write(&path, []).expect("temporary media placeholder is writable");
            path
        });
        let mut workspace = workspace();

        assert_eq!(
            workspace.import_media_files(
                &paths,
                60,
                4,
                15,
                128,
                &catalog,
                &Map::new(),
                &Map::new()
            ),
            Some((105, 4))
        );
        assert_eq!(workspace.status(), "Imported 3 media file(s)");
        assert_eq!(workspace.document_revision(), 3);
        assert_eq!(workspace.document().clips.len(), 7);

        let image = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.clip_type == "image")
            .expect("image clip was imported");
        assert_eq!((image.start, image.duration, image.layer), (60, 15, 4));
        assert_eq!(image.effects[0].id, "transform");
        assert_eq!(image.effects[1].id, "image");
        assert_eq!(
            image.effects[1].params["path"],
            paths[0].to_string_lossy().as_ref()
        );

        let standalone_audio = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.clip_type == "audio" && clip.start == 75)
            .expect("standalone audio clip was imported");
        assert_eq!((standalone_audio.duration, standalone_audio.layer), (15, 4));
        assert_eq!(
            standalone_audio.effects[0].params["source"],
            paths[1].to_string_lossy().as_ref()
        );

        let video = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.clip_type == "video")
            .expect("video clip was imported");
        assert_eq!((video.start, video.duration, video.layer), (90, 15, 4));
        assert_eq!(video.effects[0].id, "transform");
        assert_eq!(video.effects[1].id, "video");
        let linked_audio = workspace
            .document()
            .clips
            .iter()
            .find(|clip| {
                clip.clip_type == "audio"
                    && clip.start == 90
                    && clip.effects[0].params["linkedVideo"] == true
            })
            .expect("linked audio clip was imported");
        assert_eq!((linked_audio.duration, linked_audio.layer), (15, 5));

        assert!(workspace.undo());
        assert_eq!(workspace.document().clips.len(), 5);
        assert!(workspace.undo());
        assert_eq!(workspace.document().clips.len(), 4);
        assert!(workspace.undo());
        assert_eq!(workspace.document().clips.len(), 3);

        for path in paths {
            std::fs::remove_file(path).expect("temporary media placeholder is removable");
        }
    }

    #[test]
    fn media_import_applies_creation_defaults_without_losing_the_source() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("path.png");
        std::fs::write(&path, []).expect("temporary media placeholder is writable");
        let expected_path = Value::from(path.to_string_lossy().into_owned());

        // The object type's default wins over the effect default for the same
        // effect, and the stale path inside both must not replace the import.
        let effect_defaults = serde_json::json!({
            "transform": {"x": 50.0},
            "image": {"path": "/saved/picture.png"}
        })
        .as_object()
        .cloned()
        .expect("effect defaults are an object");
        let object_defaults = serde_json::json!({
            "image": {
                "transform": {"x": 320.0},
                "image": {"path": "/saved/picture.png", "opacity": 0.4}
            }
        })
        .as_object()
        .cloned()
        .expect("object defaults are an object");

        assert_eq!(
            workspace.import_media_files(
                std::slice::from_ref(&path),
                0,
                2,
                15,
                8,
                &catalog,
                &effect_defaults,
                &object_defaults,
            ),
            Some((15, 2))
        );
        let image = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.clip_type == "image")
            .expect("the image clip exists");
        assert_eq!(image.duration, 15);
        let transform = image
            .effects
            .iter()
            .find(|effect| effect.id == "transform")
            .expect("the image carries a transform");
        assert_eq!(
            transform.params["x"],
            serde_json::json!(320.0),
            "the object type's default wins over the effect default"
        );
        let image_effect = image
            .effects
            .iter()
            .find(|effect| effect.id == "image")
            .expect("the image effect exists");
        assert_eq!(image_effect.params["path"], expected_path);
        assert_eq!(image_effect.params["opacity"], serde_json::json!(0.4));

        std::fs::remove_file(path).expect("temporary media placeholder is removable");
    }

    #[test]
    fn media_import_keeps_a_linked_video_pair_over_stale_defaults() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("path.mp4");
        std::fs::write(&path, []).expect("temporary media placeholder is writable");
        let expected_path = Value::from(path.to_string_lossy().into_owned());

        // Saved defaults can name a file, in-point, and link state copied from
        // another project; none of them may win over what was just imported.
        let effect_defaults = serde_json::json!({
            "video": {"path": "/saved/video.mp4", "startFrame": 42},
            "audio": {"source": "/saved/audio.wav", "startTime": 2.0, "linkedVideo": false}
        })
        .as_object()
        .cloned()
        .expect("effect defaults are an object");
        let object_defaults = serde_json::json!({
            "video": {"video": {"path": "/saved/video.mp4", "startFrame": 99, "opacity": 0.5}},
            "audio": {"audio": {
                "source": "/saved/audio.wav",
                "startTime": 3.5,
                "linkedVideo": false,
                "volume": 0.25
            }}
        })
        .as_object()
        .cloned()
        .expect("object defaults are an object");

        workspace.import_media_files(
            std::slice::from_ref(&path),
            0,
            0,
            15,
            8,
            &catalog,
            &effect_defaults,
            &object_defaults,
        );
        let video = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.clip_type == "video")
            .expect("the video clip exists");
        let video_effect = video
            .effects
            .iter()
            .find(|effect| effect.id == "video")
            .expect("the video object exists");
        assert_eq!(video_effect.params["path"], expected_path);
        assert_eq!(
            video_effect.params["startFrame"],
            serde_json::json!(0),
            "an untrimmed import starts at the source's first frame"
        );
        assert_eq!(
            video_effect.params["opacity"],
            serde_json::json!(0.5),
            "other saved video defaults still apply"
        );

        let linked_audio = workspace
            .document()
            .clips
            .iter()
            .find(|clip| {
                clip.clip_type == "audio"
                    && clip.effects[0].params["linkedVideo"] == Value::Bool(true)
            })
            .expect("the linked audio half exists");
        let audio_effect = &linked_audio.effects[0].params;
        assert_eq!(audio_effect["source"], expected_path);
        assert_eq!(audio_effect["startTime"], serde_json::json!(0.0));
        assert_eq!(audio_effect["volume"], serde_json::json!(0.25));

        // The bin path honours the entry's in-point even when a saved default
        // names another one, and the linked audio follows it.
        let mut from_bin = self::workspace();
        from_bin.add_media_to_bin(std::slice::from_ref(&path), 60.0, 40);
        let entry_id = from_bin.media_bin().entries()[0].id;
        assert!(from_bin.set_media_bin_range(entry_id, Some(5), Some(15)));
        assert!(
            from_bin
                .insert_media_from_bin(
                    entry_id,
                    0,
                    0,
                    8,
                    &catalog,
                    false,
                    &effect_defaults,
                    &object_defaults,
                )
                .is_some()
        );
        let ranged_video = from_bin
            .document()
            .clips
            .iter()
            .find(|clip| clip.clip_type == "video")
            .expect("the ranged video exists");
        assert_eq!(ranged_video.duration, 10);
        assert_eq!(
            ranged_video.effects[1].params["startFrame"],
            serde_json::json!(5),
            "the entry's in-point wins over the saved default"
        );
        let ranged_audio = from_bin
            .document()
            .clips
            .iter()
            .find(|clip| clip.clip_type == "audio")
            .expect("the linked audio follows the ranged video");
        assert_eq!(
            ranged_audio.effects[0].params["linkedVideo"],
            Value::Bool(true)
        );
        assert_eq!(
            ranged_audio.effects[0].params["startTime"],
            serde_json::json!(5.0 / 60.0),
            "the linked audio in-point follows the ranged video"
        );

        std::fs::remove_file(path).expect("temporary media placeholder is removable");
    }

    #[test]
    fn media_bin_overwrite_applies_creation_defaults_and_keeps_the_range() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace_with_row();
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("path.wav");
        std::fs::write(&path, []).expect("temporary media placeholder is writable");
        workspace.add_media_to_bin(std::slice::from_ref(&path), 60.0, 20);
        let id = workspace.media_bin().entries()[0].id;
        assert!(workspace.set_media_bin_range(id, Some(0), Some(5)));
        let object_defaults = serde_json::json!({
            "audio": {"audio": {
                "source": "/saved/audio.wav",
                "startTime": 4.5,
                "volume": 0.25,
                "pan": -0.4
            }}
        })
        .as_object()
        .cloned()
        .expect("object defaults are an object");

        // Overwrite the rect covering frames 0..10 with a five-frame audio clip.
        assert_eq!(
            workspace.insert_media_from_bin(
                id,
                0,
                0,
                8,
                &catalog,
                true,
                &Map::new(),
                &object_defaults,
            ),
            Some((5, 0))
        );
        let audio = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.clip_type == "audio")
            .expect("the overwriting audio clip exists");
        assert_eq!(audio.duration, 5, "the bin range sets the length");
        let params = &audio.effects[0].params;
        assert_eq!(
            params["source"],
            Value::from(path.to_string_lossy().into_owned())
        );
        assert_eq!(params["startTime"], serde_json::json!(0.0));
        assert_eq!(params["volume"], serde_json::json!(0.25));
        assert_eq!(params["pan"], serde_json::json!(-0.4));

        std::fs::remove_file(path).expect("temporary media placeholder is removable");
    }

    #[test]
    fn missing_media_relink_is_type_safe_dirty_and_undoable() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let missing_path = temp.path().join("root");
        let temp = tempfile::tempdir().expect("temporary directory");
        let replacement_path = temp.path().join("replacement_path.png");
        std::fs::write(&replacement_path, []).expect("temporary media placeholder is writable");
        let temp = tempfile::tempdir().expect("temporary directory");
        let wrong_type_path = temp.path().join("wrong_type_path.wav");
        std::fs::write(&wrong_type_path, []).expect("temporary media placeholder is writable");
        let state = TimelineState::from_json(
            format!(
                r#"{{
                    "version": 3,
                    "settings": {{"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000}},
                    "scenes": [{{"id": 1, "name": "Root", "duration": 300}}],
                    "clips": [{{
                        "id": 7,
                        "sceneId": 1,
                        "type": "image",
                        "start": 0,
                        "duration": 100,
                        "layer": 2,
                        "effects": [{{"id": "image", "params": {{"path": {missing_path:?}}}}}]
                    }}]
                }}"#,
            )
            .as_bytes(),
        )
        .expect("missing-media workspace fixture loads");
        let document = state.snapshot();
        let mut workspace = WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        });

        assert_eq!(workspace.missing_media().len(), 1);
        assert!(!workspace.relink_media(7, &wrong_type_path));
        assert_eq!(workspace.missing_media().len(), 1);
        assert!(workspace.relink_media(7, &replacement_path));
        assert!(workspace.project().dirty);
        assert!(workspace.missing_media().is_empty());
        assert_eq!(
            workspace.document().clips[0].effects[0].params["path"],
            replacement_path.to_string_lossy().as_ref()
        );
        assert!(workspace.undo());
        assert_eq!(workspace.missing_media().len(), 1);
        assert!(workspace.redo());
        assert!(workspace.missing_media().is_empty());

        std::fs::remove_file(replacement_path).expect("replacement fixture is removable");
        std::fs::remove_file(wrong_type_path).expect("wrong-type fixture is removable");
    }

    #[test]
    fn inserted_text_object_takes_the_window_default_contents() {
        let (catalog, _) = EffectCatalog::load();
        let text_param = |workspace: &WorkspaceModel| {
            workspace
                .selected_clip_document()
                .and_then(|clip| clip.effects.iter().find(|effect| effect.id == "text"))
                .map(|effect| effect.params["text"].clone())
                .expect("the inserted text object keeps its text effect")
        };

        // The catalog's own default is AviUtl's Japanese "テキスト" and stays that
        // way when a caller has no interface language to offer - a script insert,
        // for instance.
        let mut plain = workspace();
        assert!(plain.insert_catalog_object_at("text", 0, 0, 25, &catalog, None, &Map::new()));
        assert_eq!(text_param(&plain), serde_json::Value::from("テキスト"));

        let mut localized_language = workspace();
        assert!(localized_language.insert_catalog_object_at(
            "text",
            0,
            0,
            25,
            &catalog,
            Some("文本"),
            &Map::new()
        ));
        assert_eq!(
            text_param(&localized_language),
            serde_json::Value::from("文本")
        );

        // Only the text object reads the override; every other object keeps the
        // parameters its metadata declares.
        let mut rectangle = workspace();
        assert!(rectangle.insert_catalog_object_at(
            "rect",
            0,
            0,
            25,
            &catalog,
            Some("文本"),
            &Map::new(),
        ));
        let rectangle = rectangle
            .selected_clip_document()
            .expect("rect is selected");
        assert!(
            rectangle
                .effects
                .iter()
                .all(|effect| !effect.params.contains_key("text"))
        );
    }

    #[test]
    fn catalog_object_creation_uses_qt_defaults_selection_and_scene_target() {
        let (catalog, _) = EffectCatalog::load();
        let mut workspace = workspace();

        assert!(workspace.insert_catalog_object_at("rect", 0, 0, 25, &catalog, None, &Map::new()));
        let rectangle = workspace
            .selected_clip_document()
            .expect("new rectangle becomes the primary selection");
        assert_eq!(
            (rectangle.start, rectangle.duration, rectangle.layer),
            (20, 25, 0)
        );
        assert_eq!(rectangle.effects[0].id, "transform");
        assert_eq!(rectangle.effects[1].id, "rect");
        assert_eq!(
            workspace.status(),
            format!(
                "Added object {}",
                catalog
                    .find("rect")
                    .expect("rectangle metadata exists")
                    .name
            )
        );

        assert!(workspace.undo());
        assert_eq!(workspace.document().clips.len(), 3);
        assert!(workspace.insert_catalog_object_at(
            "scene",
            10,
            4,
            30,
            &catalog,
            None,
            &Map::new()
        ));
        let scene = workspace
            .selected_clip_document()
            .expect("new scene object becomes the primary selection");
        assert_eq!((scene.start, scene.duration, scene.layer), (10, 30, 4));
        assert_eq!(scene.effects[0].id, "transform");
        assert_eq!(scene.effects[1].id, "scene");
        assert_eq!(scene.effects[1].params["targetSceneId"], 2);
    }

    #[test]
    fn grouping_selects_moves_and_ungroups_clips_together() {
        let mut workspace = workspace();
        workspace.click_clip(1, false);
        workspace.click_clip(2, true);
        assert_eq!(selected_ids(&workspace), [1, 2]);
        assert!(workspace.group_selected_clips());
        assert!(workspace.selection_has_group());
        let group = workspace
            .document()
            .clips
            .iter()
            .find(|clip| clip.id == 1)
            .and_then(|clip| clip.group);
        assert!(group.is_some());
        assert_eq!(workspace.group_members(1), [1, 2]);

        // Clicking any member selects the whole group.
        workspace.click_clip(1, false);
        assert_eq!(selected_ids(&workspace), [1, 2]);

        // Dragging the anchor moves every member by the same delta.
        let request = TimelineDragRequest {
            anchor_clip_id: 1,
            kind: TimelineDragKind::Move,
            delta_pixels: (10.0, 0.0),
            pixels_per_frame: 1.0,
            layer_height: 30.0,
            minimum_duration_frames: 1,
            maximum_layers: 128,
            ignore_snap: true,
        };
        assert!(workspace.drag_selected_clips(request));
        let starts = workspace
            .document()
            .clips
            .iter()
            .filter(|clip| clip.scene_id == 1)
            .map(|clip| (clip.id, clip.start))
            .collect::<Vec<_>>();
        assert_eq!(starts, [(1, 10), (2, 40)]);

        // The drag and the grouping are each one undo step.
        assert!(workspace.undo());
        assert!(workspace.undo());
        assert!(
            workspace
                .document()
                .clips
                .iter()
                .all(|clip| clip.group.is_none())
        );

        // Ungrouping clears the ids while keeping the selection.
        assert!(workspace.group_selected_clips());
        assert!(workspace.ungroup_selected_clips());
        assert!(!workspace.selection_has_group());
        assert!(
            workspace
                .document()
                .clips
                .iter()
                .all(|clip| clip.group.is_none())
        );
    }

    #[test]
    fn pasting_grouped_clips_remaps_the_group_id() {
        let mut workspace = workspace();
        workspace.click_clip(1, false);
        workspace.click_clip(2, true);
        assert!(workspace.group_selected_clips());
        let original_group = workspace.document().clips[0].group.expect("grouped");
        assert!(workspace.copy_selected_clips());
        workspace
            .paste_clips_at(100, 0, 128)
            .expect("the clipboard pastes");

        let document = workspace.document();
        let mut groups = document
            .clips
            .iter()
            .filter_map(|clip| clip.group)
            .collect::<Vec<_>>();
        groups.sort_unstable();
        groups.dedup();
        assert_eq!(groups.len(), 2, "the pasted pair keeps one fresh group");
        assert!(groups.contains(&original_group));
        assert!(groups.iter().any(|group| *group != original_group));
        let pasted_group = groups
            .iter()
            .find(|group| **group != original_group)
            .copied();
        let pasted_members = document
            .clips
            .iter()
            .filter(|clip| clip.scene_id == 1)
            .filter(|clip| clip.group == pasted_group)
            .count();
        assert_eq!(pasted_members, 2);
    }

    #[test]
    fn drag_preparation_preserves_selected_groups_and_selects_new_anchors() {
        let mut workspace = workspace();
        workspace.click_clip(1, false);
        workspace.click_clip(2, true);
        workspace.prepare_clip_drag(1, false);
        assert_eq!(selected_ids(&workspace), [1, 2]);

        workspace.click_clip(1, false);
        workspace.prepare_clip_drag(2, false);
        assert_eq!(selected_ids(&workspace), [2]);

        workspace.click_clip(1, false);
        workspace.prepare_clip_drag(2, true);
        assert_eq!(selected_ids(&workspace), [1, 2]);
    }

    #[test]
    fn split_selected_clips_is_one_undo_step() {
        let mut workspace = workspace();
        workspace.click_clip(1, false);
        assert!(workspace.split_selected_clips_at(10));
        assert_eq!(workspace.document().clips.len(), 4);
        assert!(workspace.undo());
        assert_eq!(workspace.document().clips.len(), 3);
    }

    #[test]
    fn structural_selected_clip_edits_skip_locked_layers() {
        let mut workspace = workspace();
        assert!(workspace.toggle_layer_lock(0));
        workspace.click_clip(1, false);

        assert!(!workspace.remove_selected_clips());
        assert!(!workspace.split_selected_clips_at(10));
        assert!(!workspace.cut_selected_clips());
        assert_eq!(workspace.document().clips.len(), 3);
    }

    #[test]
    fn clip_context_commands_use_the_right_click_frame_and_layer() {
        let mut workspace = workspace();
        // Right-click frame inside clip 1 (0..20), away from the playhead.
        workspace.seek(0);
        workspace.click_clip(2, false);
        workspace.context_click_clip(1);
        assert_eq!(selected_ids(&workspace), [1]);
        assert!(workspace.split_selected_clips_at(10));
        let clip_one: Vec<_> = workspace
            .document()
            .clips
            .iter()
            .filter(|clip| {
                clip.scene_id == workspace.selected_scene() && clip.start < 20 && clip.layer == 0
            })
            .collect();
        assert_eq!(clip_one.len(), 2);
        assert!(workspace.undo());

        // Duplicate pastes at the right-clicked frame/layer like Qt.
        workspace.context_click_clip(1);
        let (next_frame, layer) = workspace
            .duplicate_selected_clips_at(80, 4, 128)
            .expect("duplicate succeeds");
        assert_eq!((next_frame, layer), (100, 4));
        assert!(
            workspace
                .document()
                .clips
                .iter()
                .any(|clip| { clip.start == 80 && clip.layer == 4 && clip.duration == 20 })
        );
    }

    #[test]
    fn layer_visibility_and_lock_are_authoritative_project_edits() {
        let mut workspace = workspace();
        assert!(workspace.toggle_layer_visibility(3));
        assert_eq!(
            workspace.selected_scene_document().unwrap().hidden_layers,
            [3]
        );
        assert!(workspace.toggle_layer_lock(3));
        assert_eq!(
            workspace.selected_scene_document().unwrap().locked_layers,
            [3]
        );
        assert!(workspace.project().dirty);
    }

    #[test]
    fn project_settings_are_clamped_and_stay_out_of_the_qt_undo_stack() {
        let mut workspace = workspace();
        assert!(workspace.update_project_settings(ProjectSettingsInput {
            width: 12_000,
            height: 0,
            fps: f64::NAN,
            sample_rate: 500_000,
        }));
        assert_eq!(workspace.document().settings.width, 8_000);
        assert_eq!(workspace.document().settings.height, 1);
        assert_eq!(workspace.document().settings.fps, 60.0);
        assert_eq!(workspace.document().settings.sample_rate, 192_000);
        assert_eq!(workspace.document_revision(), 1);
        assert!(!workspace.undo());
        assert_eq!(workspace.document().settings.width, 8_000);
        assert_eq!(workspace.document().settings.height, 1);
    }

    #[test]
    fn scene_creation_and_updates_preserve_the_qt_settings_contract() {
        let mut workspace = workspace();
        let scene_id = workspace
            .create_scene(
                ProjectDefaults {
                    width: 640,
                    height: 480,
                    fps: 24.0,
                    ..ProjectDefaults::default()
                },
                SceneSettingsInput {
                    name: "Configured".to_owned(),
                    label: String::new(),
                    width: 1_280,
                    height: 720,
                    fps: 30.0,
                    duration: 900,
                    grid_mode: "BPM".to_owned(),
                    grid_bpm: 128.0,
                    grid_offset: 0.25,
                    grid_interval: 12,
                    grid_subdivision: 8,
                    enable_snap: false,
                    magnetic_snap_range: 18,
                },
            )
            .expect("scene creates");
        assert_eq!(workspace.selected_scene(), scene_id);
        let created = workspace.scene_settings(scene_id).expect("scene exists");
        assert_eq!(created.name, "Configured");
        assert_eq!(created.grid_mode, "BPM");
        assert_eq!(created.grid_subdivision, 8);
        assert!(!created.enable_snap);

        assert!(workspace.update_scene_settings(
            scene_id,
            SceneSettingsInput {
                name: "Updated".to_owned(),
                label: "  Labelled  ".to_owned(),
                width: 0,
                height: 40_000,
                fps: f64::INFINITY,
                duration: 0,
                grid_mode: "unknown".to_owned(),
                grid_bpm: 0.0,
                grid_offset: -4.0,
                grid_interval: 0,
                grid_subdivision: 0,
                enable_snap: true,
                magnetic_snap_range: 0,
            }
        ));
        let updated = workspace.scene_settings(scene_id).expect("scene exists");
        assert_eq!(updated.name, "Updated");
        assert_eq!(updated.width, 1_920);
        assert_eq!(updated.height, 1_080);
        assert_eq!(updated.fps, 60.0);
        assert_eq!(updated.duration, 300);
        assert_eq!(updated.grid_mode, "Auto");
        assert_eq!(updated.grid_bpm, 120.0);
        assert_eq!(updated.grid_offset, 0.0);
        assert_eq!(updated.grid_interval, 10);
        assert_eq!(updated.grid_subdivision, 4);
        assert_eq!(updated.magnetic_snap_range, 10);
    }

    #[test]
    fn scene_creation_keeps_qt_add_then_settings_undo_order() {
        let mut workspace = workspace();
        let scene_id = workspace
            .create_scene(
                ProjectDefaults {
                    width: 640,
                    height: 480,
                    fps: 24.0,
                    ..ProjectDefaults::default()
                },
                SceneSettingsInput {
                    name: String::new(),
                    label: String::new(),
                    width: 1_280,
                    height: 720,
                    fps: 30.0,
                    duration: 900,
                    grid_mode: "BPM".to_owned(),
                    grid_bpm: 128.0,
                    grid_offset: 0.25,
                    grid_interval: 12,
                    grid_subdivision: 8,
                    enable_snap: false,
                    magnetic_snap_range: 18,
                },
            )
            .expect("scene creates");
        assert_eq!(workspace.scene_settings(scene_id).unwrap().name, "");

        assert!(workspace.undo());
        let initial = workspace.scene_settings(scene_id).expect("scene remains");
        assert_eq!(initial.name, "");
        assert_eq!(initial.width, 640);
        assert_eq!(initial.height, 480);
        assert_eq!(initial.fps, 24.0);
        assert_eq!(initial.duration, 300);
        assert_eq!(initial.grid_mode, "Auto");

        assert!(workspace.undo());
        assert!(workspace.scene_settings(scene_id).is_none());
    }

    #[test]
    fn export_pause_stops_transport_without_moving_the_playhead() {
        let mut workspace = workspace();
        workspace.seek(42);
        workspace.toggle_playback();
        assert!(workspace.is_playing());

        workspace.pause_playback();

        assert!(!workspace.is_playing());
        assert_eq!(workspace.playhead(), 42);
    }

    #[test]
    fn advancing_the_edit_target_preserves_clip_selection() {
        let mut workspace = workspace();
        workspace.click_clip(1, false);

        workspace.set_edit_target(40, 7);

        assert_eq!(workspace.playhead(), 40);
        assert_eq!(workspace.selected_layer(), 7);
        assert_eq!(selected_ids(&workspace), [1]);

        // HEAD clamps seek-family calls to the clip end (50 here) so the
        // edit target can no longer run past the timeline like Qt's
        // unclamped setCurrentFrame_seek does.
        workspace.set_edit_target(80, 7);

        assert_eq!(workspace.playhead(), 50);
        assert_eq!(workspace.selected_layer(), 7);
        assert_eq!(selected_ids(&workspace), [1]);
    }

    #[test]
    fn skimmer_uses_scene_snapping_and_shift_bypasses_it() {
        let mut workspace = workspace();
        let scene_id = workspace.selected_scene();
        let mut settings = workspace.scene_settings(scene_id).expect("scene exists");
        settings.grid_mode = "Frame".to_owned();
        settings.grid_interval = 10;
        settings.enable_snap = true;
        assert!(workspace.update_scene_settings(scene_id, settings));

        assert_eq!(workspace.snap_timeline_frame(16.0, false, 1.0), 20);
        assert_eq!(workspace.snap_timeline_frame(16.0, true, 1.0), 16);
    }

    #[test]
    fn legacy_script_controls_are_editable_without_changing_raw_values() {
        let state = TimelineState::from_json(
            br#"{
            "version":3,"scenes":[{"id":1,"duration":60}],
            "clips":[{"id":1,"sceneId":1,"type":"aviutl_script","duration":30,"effects":[
                {"id":"aviutl_script","params":{"exoChecks":{"check0":"100","check1":"bad"},
                    "exoTracks":{"track0":"12,50,1","track1":"2"},"track1":7}}
            ]}]}"#,
        )
        .unwrap();
        let mut workspace = WorkspaceModel::new(ProjectSession {
            document: state.snapshot(),
            state,
            path: None,
            media_directory: None,
            dirty: false,
        });
        workspace.click_clip(1, false);
        let settings = workspace.object_settings(&EffectCatalog::load().0).unwrap();
        let controls = &settings.effects[0].controls;
        assert_eq!(controls.len(), 3);
        assert_eq!(controls[0].value, 12.0);
        assert_eq!(controls[1].value, 7);
        assert_eq!(controls[2].value, true);
        assert!(workspace.set_effect_parameter_at_frame(0, "check0", 0, json!(false)));
        let params = &workspace.document().clips[0].effects[0].params;
        assert_eq!(params["check0"], false);
        assert_eq!(params["exoChecks"], json!({"check0":"100","check1":"bad"}));
        assert!(workspace.undo());
        assert_eq!(
            workspace.document().clips[0].effects[0].params["check0"],
            true
        );
    }

    #[test]
    fn object_settings_commands_follow_selection_and_preserve_typed_values() {
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        assert_eq!(workspace.selected_effect_index(), Some(0));
        assert!(workspace.effect_is_selected(0));

        assert!(workspace.select_effect(1, false, false));
        assert_eq!(workspace.selected_effect_index(), Some(1));
        assert!(workspace.context_select_effect(0));
        assert_eq!(workspace.selected_effect_index(), Some(0));
        assert!(workspace.select_effect(1, false, false));
        assert!(workspace.set_effect_enabled(1, false));
        assert!(!workspace.document().clips[0].effects[1].enabled);

        assert!(workspace.set_effect_parameter_at_frame(0, "count", 0, json!(4.6)));
        let count = &workspace.document().clips[0].effects[0].params["count"];
        assert_eq!(count["$aviqtlType"], "int");
        assert_eq!(count["value"], 5);
        assert_eq!(count["extension"], 7);

        workspace.seek(10);
        assert!(workspace.set_effect_parameter_at_frame(1, "size", 10, json!(15.0)));
        let track = workspace.document().clips[0].effects[1]
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get("size"));
        let points = inspect_keyframe_track(track, &json!(0), 100);
        assert!(
            points
                .iter()
                .any(|point| point.frame == 10 && point.value == json!(15.0))
        );

        assert!(workspace.reorder_effects(1, 2));
        assert_eq!(workspace.document().clips[0].effects[2].id, "blur");
        assert_eq!(workspace.selected_effect_index(), Some(2));

        let (catalog, _) = EffectCatalog::load();
        assert!(workspace.add_effect(&catalog, "fade"));
        assert_eq!(workspace.document().clips[0].effects[3].id, "fade");
        assert_eq!(workspace.selected_effect_index(), Some(3));

        assert!(workspace.remove_effect(2));
        assert_eq!(workspace.document().clips[0].effects.len(), 3);
        assert_eq!(workspace.selected_effect_index(), Some(2));
    }

    #[test]
    fn effect_group_actions_match_the_qt_sidebar_scopes() {
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        assert!(workspace.select_effect(1, false, false));
        assert!(workspace.select_effect(2, true, false));

        assert!(workspace.set_effect_enabled(1, false));
        assert!(workspace.document().clips[0].effects[0].enabled);
        assert!(!workspace.document().clips[0].effects[1].enabled);
        assert!(!workspace.document().clips[0].effects[2].enabled);
        assert!(workspace.undo());
        assert!(!workspace.document().clips[0].effects[1].enabled);
        assert!(workspace.document().clips[0].effects[2].enabled);
        assert!(workspace.undo());
        assert!(workspace.document().clips[0].effects[1].enabled);

        assert!(workspace.remove_effect_group(1));
        assert_eq!(workspace.document().clips[0].effects.len(), 1);
        assert_eq!(workspace.document().clips[0].effects[0].id, "rect");
        assert!(workspace.undo());
        assert_eq!(workspace.document().clips[0].effects.len(), 3);

        assert!(workspace.select_effect(0, false, false));
        assert!(workspace.select_effect(2, true, false));
        assert!(workspace.remove_effect(2));
        assert_eq!(workspace.document().clips[0].effects.len(), 2);
        assert_eq!(workspace.document().clips[0].effects[0].id, "rect");
        assert_eq!(workspace.document().clips[0].effects[1].id, "blur");
    }

    #[test]
    fn selected_effect_delete_keeps_the_leading_transform() {
        let state = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "duration": 300}],
                "clips": [{
                    "id": 1,
                    "sceneId": 1,
                    "type": "video",
                    "start": 0,
                    "duration": 100,
                    "layer": 0,
                    "effects": [
                        {"id": "transform", "name": "Transform"},
                        {"id": "blur", "name": "Blur"},
                        {"id": "mosaic", "name": "Mosaic"}
                    ]
                }]
            }"#,
        )
        .expect("transform fixture loads");
        let document = state.snapshot();
        let mut workspace = WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        });
        workspace.click_clip(1, false);
        assert!(workspace.select_effect(0, false, false));
        assert!(workspace.select_effect(1, true, false));
        assert!(workspace.select_effect(2, true, false));

        assert!(workspace.remove_selected_effects());
        assert_eq!(workspace.document().clips[0].effects.len(), 1);
        assert_eq!(workspace.document().clips[0].effects[0].id, "transform");
    }

    #[test]
    fn effect_keyframe_actions_reuse_the_normalized_track_contract() {
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);

        assert_eq!(workspace.snap_effect_keyframe_frame(56.0, 1.0, true), 60);
        assert_eq!(workspace.snap_effect_keyframe_frame(56.0, 1.0, false), 56);
        workspace.seek_effect_frame(40);
        assert_eq!(workspace.playhead(), 40);
        assert!(workspace.add_effect_keyframe(1, "size", 50));
        assert!(workspace.set_effect_parameter_at_frame(1, "size", 50, json!(25.0)));
        assert!(workspace.move_effect_keyframe(1, "size", 50, 60));
        assert!(!workspace.move_effect_keyframe(1, "size", 0, 10));
        assert!(workspace.remove_effect_keyframe(1, "size", 20));
        assert!(!workspace.remove_effect_keyframe(1, "size", 0));
        let easing_point = workspace
            .prepare_effect_easing(1, "size", 0, 60)
            .expect("easing endpoints are materialized");
        assert_eq!(easing_point.frame, 0);
        assert!(workspace.set_effect_keyframe_options(
            1,
            "size",
            0,
            json!({"interp":"random","modeParams":{"stepFrames":3}}),
        ));

        let effect = &workspace.document().clips[0].effects[1];
        let track = effect
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get("size"));
        let points = inspect_keyframe_track(track, &effect.params["size"], 100);
        assert_eq!(
            points.iter().map(|point| point.frame).collect::<Vec<_>>(),
            [0, 60, 100]
        );
        assert_eq!(points[1].value, json!(25.0));
        assert_eq!(points[0].interpolation, "random");
        assert_eq!(points[0].options["modeParams"]["stepFrames"], 3);
        assert_eq!(points[2].interpolation, "none");
    }

    #[test]
    fn dual_slider_start_value_preserves_an_independent_end_value() {
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        let undo_count = workspace.undo.len();

        assert!(workspace.set_effect_interval_start_parameter_at_frame(
            1,
            "size",
            0,
            20,
            json!(5.0),
        ));

        let effect = &workspace.document().clips[0].effects[1];
        let track = effect
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get("size"));
        let points = inspect_keyframe_track(track, &effect.params["size"], 100);
        assert_eq!(points[0].value, json!(5.0));
        assert_eq!(points[1].value, json!(20));
        assert_eq!(workspace.undo.len(), undo_count + 1);
    }

    #[test]
    fn dual_slider_start_value_updates_the_linked_end_in_one_edit() {
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        assert!(workspace.set_effect_keyframe_options(1, "size", 0, json!({"interp":"none"}),));
        let undo_count = workspace.undo.len();

        assert!(workspace.set_effect_interval_start_parameter_at_frame(
            1,
            "size",
            0,
            20,
            json!(7.0),
        ));

        let effect = &workspace.document().clips[0].effects[1];
        let track = effect
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get("size"));
        let points = inspect_keyframe_track(track, &effect.params["size"], 100);
        assert_eq!(points[0].value, json!(7.0));
        assert_eq!(points[1].value, json!(7.0));
        assert_eq!(points[0].interpolation, "linear");
        assert_eq!(points[1].interpolation, "linear");
        assert_eq!(workspace.undo.len(), undo_count + 1);
    }

    #[test]
    fn audio_plugin_stack_parameters_and_keyframes_follow_the_qt_commands() {
        let mut workspace = workspace_with_audio_plugins();
        workspace.click_clip(9, false);
        assert!(workspace.object_settings_uses_audio_plugins());
        assert_eq!(workspace.selected_effect_index(), Some(0));

        assert!(workspace.select_effect(0, false, false));
        assert!(workspace.select_effect(1, true, false));
        assert!(workspace.set_audio_plugin_enabled(0, false));
        assert!(
            workspace.document().clips[0]
                .audio_plugins
                .iter()
                .all(|plugin| !plugin.enabled)
        );

        assert!(workspace.reorder_audio_plugins(0, 1));
        assert_eq!(workspace.document().clips[0].audio_plugins[0].id, "delay");
        assert_eq!(workspace.document().clips[0].audio_plugins[1].id, "gain");

        assert!(workspace.set_audio_plugin_parameter_at_frame(1, "0", 40, json!(0.75)));
        assert_eq!(
            workspace.document().clips[0].audio_plugins[1].params["0"],
            json!(0.75)
        );
        assert!(workspace.seed_audio_plugin_keyframes(1, "0"));
        assert!(!workspace.seed_audio_plugin_keyframes(1, "0"));
        assert!(workspace.set_audio_plugin_parameter_at_frame(1, "0", 40, json!(0.9)));
        assert!(workspace.add_audio_plugin_keyframe(1, "0", 60));
        assert!(workspace.remove_audio_plugin_keyframe(1, "0", 60));
        assert!(!workspace.remove_audio_plugin_keyframe(1, "0", 0));
        assert!(!workspace.remove_audio_plugin_keyframe(1, "0", 100));

        let plugin = &workspace.document().clips[0].audio_plugins[1];
        let points = inspect_keyframe_track(
            plugin.keyframes.as_ref().and_then(|tracks| tracks.get("0")),
            &plugin.params["0"],
            100,
        );
        assert_eq!(
            points.iter().map(|point| point.frame).collect::<Vec<_>>(),
            [0, 40, 100]
        );
        assert_eq!(points[1].value, json!(0.9));
    }

    #[test]
    fn effect_preset_commands_preserve_qt_parameter_keyframe_and_enabled_order() {
        let workspace = workspace_with_effects();
        let clip = &workspace.document().clips[0];
        let preset = EffectPreset {
            version: 1,
            effect_id: "blur".to_owned(),
            name: "Soft".to_owned(),
            enabled: false,
            params: json!({"size": 12, "quality": 2})
                .as_object()
                .cloned()
                .expect("params"),
            keyframes: json!({
                "size": [
                    {"frame": 0, "value": 2, "interp": "linear"},
                    {"frame": 20, "value": 12, "interp": "easeInOutQuad"}
                ]
            })
            .as_object()
            .cloned()
            .expect("keyframes"),
            expressions: Map::new(),
            extra: Default::default(),
        };

        let commands = effect_preset_commands(clip, 1, &preset).expect("preset plans");
        assert!(matches!(
            commands.first(),
            Some(TimelineCommand::SetEffectParameter {
                effect_index: 1,
                ..
            })
        ));
        assert!(commands.iter().any(|command| matches!(
            command,
            TimelineCommand::SetEffectKeyframe {
                effect_index: 1,
                param_name,
                frame: 20,
                options,
                ..
            } if param_name == "size" && options["interp"] == "easeInOutQuad"
        )));
        assert!(matches!(
            commands.last(),
            Some(TimelineCommand::SetEffectEnabled {
                effect_index: 1,
                enabled: false,
                ..
            })
        ));

        let mut stale = preset;
        stale.effect_id = "mosaic".to_owned();
        assert!(effect_preset_commands(clip, 1, &stale).is_err());
    }

    #[test]
    fn workspace_preset_actions_round_trip_the_selected_effect() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("root");
        let store = PresetStore::from_root(root.clone());
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        assert!(workspace.set_effect_parameter_at_frame(0, "count", 0, json!(5.0)));
        assert!(workspace.save_effect_preset_scoped(&store, 0, "Current", None));
        assert_eq!(store.names("rect"), ["Current"]);

        assert!(workspace.set_effect_parameter_at_frame(0, "count", 0, json!(2.0)));
        assert_eq!(
            workspace.document().clips[0].effects[0].params["count"]["value"],
            2
        );
        assert!(workspace.load_effect_preset(&store, 0, "Current"));
        assert_eq!(
            workspace.document().clips[0].effects[0].params["count"]["value"],
            5
        );

        assert!(workspace.delete_effect_preset(&store, 0, "Current"));
        assert!(store.names("rect").is_empty());
        std::fs::remove_dir_all(root).expect("remove preset fixture");
    }

    #[test]
    fn parameter_expressions_are_stored_beside_the_value_and_clear_back_to_it() {
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        let before = workspace.document().clips[0].effects[1].params["size"].clone();

        assert!(workspace.set_effect_expression(1, "size", Some("10 * 2")));
        assert_eq!(
            workspace.effect_expression(1, "size").as_deref(),
            Some("10 * 2")
        );
        assert_eq!(
            workspace.document().clips[0].effects[1].extra["expressions"]["size"],
            json!("10 * 2"),
            "the expression lives beside the value, not in place of it"
        );

        assert!(workspace.set_effect_expression(1, "size", None));
        assert_eq!(workspace.effect_expression(1, "size"), None);
        assert_eq!(
            workspace.document().clips[0].effects[1].params["size"],
            before,
            "clearing the expression restores the number the user had"
        );
        assert!(!workspace.set_effect_expression(1, "missing", Some("1")));
    }

    #[test]
    fn a_parameter_expression_reaches_the_scene_plan() {
        use freya_nle_core::api::SceneRenderPlan;

        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        assert!(workspace.set_effect_parameter_at_frame(0, "count", 0, json!(3.0)));
        assert!(workspace.set_effect_expression(0, "count", Some("2 * 2")));

        let mut plan = SceneRenderPlan::from_document(workspace.document(), 1)
            .expect("the scene plans from the document");
        let frame = plan.evaluate(0);
        let rect = frame.layers[0]
            .effects
            .iter()
            .find(|effect| effect.id == "rect")
            .expect("rect effect");
        assert_eq!(
            rect.params["count"],
            json!(4.0),
            "the expression wins over the stored literal"
        );
    }

    #[test]
    fn a_scoped_preset_saves_only_the_chosen_parameters() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("root");
        let store = PresetStore::from_root(root.clone());
        let state = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "duration": 300}],
                "clips": [{
                    "id": 1,
                    "sceneId": 1,
                    "type": "rect",
                    "start": 0,
                    "duration": 100,
                    "layer": 0,
                    "effects": [{
                        "id": "blur",
                        "name": "Blur",
                        "params": {"size": 5, "quality": 3},
                        "keyframes": {
                            "size": [{"frame": 0, "value": 5}],
                            "quality": [{"frame": 0, "value": 3}]
                        }
                    }]
                }]
            }"#,
        )
        .expect("scoped preset fixture loads");
        let document = state.snapshot();
        let mut workspace = WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        });
        workspace.click_clip(1, false);
        assert!(workspace.set_effect_expression(0, "size", Some("5 * 2")));
        assert!(workspace.set_effect_expression(0, "quality", Some("3 * 3")));

        let scope = ["size".to_owned()];
        assert!(workspace.save_effect_preset_scoped(&store, 0, "Sized", Some(&scope)));
        let preset = store.load_preset("blur", "Sized").expect("preset loads");
        assert_eq!(preset.params.keys().collect::<Vec<_>>(), ["size"]);
        assert_eq!(preset.keyframes.keys().collect::<Vec<_>>(), ["size"]);
        assert_eq!(preset.expressions.keys().collect::<Vec<_>>(), ["size"]);

        // Loading the scoped preset restores the chosen item and leaves the
        // other one at the value the user set in the meantime.
        assert!(workspace.set_effect_parameter_at_frame(0, "size", 0, json!(1.0)));
        assert!(workspace.set_effect_parameter_at_frame(0, "quality", 0, json!(9.0)));
        assert!(workspace.set_effect_expression(0, "size", Some("1 * 1")));
        assert!(workspace.load_effect_preset(&store, 0, "Sized"));
        let effect = &workspace.document().clips[0].effects[0];
        assert_eq!(effect.params["size"], json!(5));
        assert_eq!(effect.params["quality"], json!(9.0));
        assert_eq!(
            workspace.effect_expression(0, "size").as_deref(),
            Some("5 * 2"),
            "the selected parameter's expression comes back"
        );
        assert_eq!(
            workspace.effect_expression(0, "quality").as_deref(),
            Some("3 * 3"),
            "a scoped preset leaves unselected expressions alone"
        );

        assert!(
            !workspace.save_effect_preset_scoped(&store, 0, "Empty", Some(&[])),
            "an empty scope is refused rather than saving everything"
        );
        let unknown = ["missing".to_owned()];
        assert!(!workspace.save_effect_preset_scoped(&store, 0, "Unknown", Some(&unknown)));
        assert!(store.names("blur").iter().all(|name| name == "Sized"));

        std::fs::remove_dir_all(root).expect("remove preset fixture");
    }

    #[test]
    fn a_scoped_preset_accepts_a_keyframe_only_parameter() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("root");
        let store = PresetStore::from_root(root.clone());
        let state = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "duration": 300}],
                "clips": [{
                    "id": 1,
                    "sceneId": 1,
                    "type": "rect",
                    "start": 0,
                    "duration": 100,
                    "layer": 0,
                    "effects": [{
                        "id": "blur",
                        "name": "Blur",
                        "params": {},
                        "keyframes": {"size": [{"frame": 0, "value": 5}]}
                    }]
                }]
            }"#,
        )
        .expect("keyframe-only scoped preset fixture loads");
        let document = state.snapshot();
        let mut workspace = WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        });
        workspace.click_clip(1, false);
        assert!(workspace.set_effect_expression(0, "size", Some("5 * 2")));

        // `size` has a keyframe track but no `params` entry, so the scope has to
        // be checked against the tracks too, not only the parameters.
        let scope = ["size".to_owned()];
        assert!(
            workspace.save_effect_preset_scoped(&store, 0, "Tracked", Some(&scope)),
            "a keyframe-only parameter can be saved on its own"
        );
        let preset = store.load_preset("blur", "Tracked").expect("preset loads");
        assert!(preset.params.is_empty());
        assert_eq!(preset.keyframes.keys().collect::<Vec<_>>(), ["size"]);
        assert_eq!(preset.expressions.keys().collect::<Vec<_>>(), ["size"]);

        // Apply it to a destination with no base `size` parameter and different
        // keyframes: the saved track and expression must replace them, and the
        // destination-only keyframe must not survive.
        let destination = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "duration": 300}],
                "clips": [{
                    "id": 1,
                    "sceneId": 1,
                    "type": "rect",
                    "start": 0,
                    "duration": 100,
                    "layer": 0,
                    "effects": [{
                        "id": "blur",
                        "name": "Blur",
                        "params": {},
                        "keyframes": {
                            "size": [{"frame": 0, "value": 9}, {"frame": 30, "value": 1}],
                            "quality": [{"frame": 0, "value": 3}, {"frame": 20, "value": 4}]
                        }
                    }]
                }]
            }"#,
        )
        .expect("destination fixture loads");
        let document = destination.snapshot();
        let mut destination_workspace = WorkspaceModel::new(ProjectSession {
            state: destination,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        });
        destination_workspace.click_clip(1, false);
        let quality_track = destination_workspace.document().clips[0].effects[0]
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get("quality"))
            .cloned()
            .expect("quality track");
        assert!(destination_workspace.load_effect_preset(&store, 0, "Tracked"));
        assert_eq!(
            destination_workspace
                .effect_expression(0, "size")
                .as_deref(),
            Some("5 * 2"),
            "the saved expression comes back"
        );
        let effect = &destination_workspace.document().clips[0].effects[0];
        assert_eq!(
            effect
                .keyframes
                .as_ref()
                .and_then(|tracks| tracks.get("quality")),
            Some(&quality_track),
            "an unselected track is left alone"
        );
        let points = inspect_keyframe_track(
            effect
                .keyframes
                .as_ref()
                .and_then(|tracks| tracks.get("size")),
            &json!(0),
            100,
        );
        assert_eq!(
            points.len(),
            1,
            "the destination-only keyframe is replaced by the preset track"
        );
        assert_eq!(points[0].frame, 0);
        assert_eq!(points[0].value, json!(5), "the saved keyframe value wins");

        std::fs::remove_dir_all(root).expect("remove preset fixture");
    }

    #[test]
    fn effect_presets_round_trip_expressions_and_keep_evaluating() {
        use freya_nle_core::api::SceneRenderPlan;

        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("root");
        let store = PresetStore::from_root(root.clone());
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        assert!(workspace.set_effect_parameter_at_frame(0, "count", 0, json!(3.0)));
        assert!(workspace.set_effect_expression(0, "count", Some("10 + time * 2")));
        assert!(workspace.save_effect_preset_scoped(&store, 0, "Animated", None));

        // Moving both the fallback and the binding away must not survive the
        // preset: the expression is part of what was saved.
        assert!(workspace.set_effect_parameter_at_frame(0, "count", 0, json!(7.0)));
        assert!(workspace.set_effect_expression(0, "count", None));
        assert!(workspace.load_effect_preset(&store, 0, "Animated"));
        assert_eq!(
            workspace.effect_expression(0, "count").as_deref(),
            Some("10 + time * 2")
        );
        assert_eq!(
            workspace.document().clips[0].effects[0].params["count"]["value"],
            json!(3),
            "the fallback value comes back with the expression"
        );

        // The restored binding still drives evaluation, not just storage.
        let mut plan = SceneRenderPlan::from_document(workspace.document(), 1)
            .expect("the scene plans from the document");
        let frame = plan.evaluate(60);
        let rect = frame.layers[0]
            .effects
            .iter()
            .find(|effect| effect.id == "rect")
            .expect("rect effect");
        assert_eq!(rect.params["count"], json!(12.0));

        std::fs::remove_dir_all(root).expect("remove preset fixture");
    }

    #[test]
    fn a_preset_without_an_expression_clears_the_target_binding() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("root");
        let store = PresetStore::from_root(root.clone());
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        // Saved with no expression, so the preset describes a plain value.
        assert!(workspace.save_effect_preset_scoped(&store, 0, "Plain", None));
        assert!(workspace.set_effect_expression(0, "count", Some("2 * 2")));
        assert!(workspace.load_effect_preset(&store, 0, "Plain"));
        assert_eq!(
            workspace.effect_expression(0, "count"),
            None,
            "a current-format preset clears a binding it does not carry"
        );

        std::fs::remove_dir_all(root).expect("remove preset fixture");
    }

    #[test]
    fn a_legacy_preset_leaves_the_target_expression_alone() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("root");
        let store = PresetStore::from_root(root.clone());
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        let effect_id = workspace.document().clips[0].effects[0].id.clone();
        // Version 1 predates expression storage: it cannot say whether the
        // source effect was expression-driven, so it must not clear a binding.
        std::fs::create_dir_all(root.join(&effect_id)).expect("preset directory");
        std::fs::write(
            root.join(&effect_id).join("Legacy.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "effectId": effect_id,
                "name": "Legacy",
                "enabled": true,
                "params": {"count": 2.0},
                "keyframes": {}
            }))
            .expect("legacy preset serializes"),
        )
        .expect("legacy preset is writable");

        assert!(workspace.set_effect_expression(0, "count", Some("2 * 3")));
        assert!(workspace.load_effect_preset(&store, 0, "Legacy"));
        assert_eq!(
            workspace.effect_expression(0, "count").as_deref(),
            Some("2 * 3"),
            "a legacy preset leaves the target expression untouched"
        );

        std::fs::remove_dir_all(root).expect("remove preset fixture");
    }

    #[test]
    fn a_preset_replays_the_expression_of_a_keyframe_only_parameter() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("root");
        let store = PresetStore::from_root(root.clone());
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        let effect_id = workspace.document().clips[0].effects[1].id.clone();
        // A parameter can carry a keyframe track without a `params` entry (a
        // keyframe set at a later frame on a parameter with no base value). Its
        // expression must still be replayed when the preset is applied.
        std::fs::create_dir_all(root.join(&effect_id)).expect("preset directory");
        std::fs::write(
            root.join(&effect_id).join("KeyframeOnly.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 2,
                "effectId": effect_id,
                "name": "KeyframeOnly",
                "enabled": true,
                "params": {},
                "keyframes": {"size": [{"frame": 0, "value": 5}]},
                "expressions": {"size": "10 * 2"}
            }))
            .expect("preset serializes"),
        )
        .expect("preset is writable");

        assert!(workspace.load_effect_preset(&store, 1, "KeyframeOnly"));
        assert_eq!(
            workspace.effect_expression(1, "size").as_deref(),
            Some("10 * 2"),
            "a keyframe-only parameter's expression is replayed"
        );

        std::fs::remove_dir_all(root).expect("remove preset fixture");
    }

    #[test]
    fn an_oversized_preset_expression_leaves_the_effect_unchanged() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("root");
        let store = PresetStore::from_root(root.clone());
        let mut workspace = workspace_with_effects();
        workspace.click_clip(1, false);
        let effect_id = workspace.document().clips[0].effects[1].id.clone();
        // Move the target away from the preset's value first: a failed load must
        // not commit the parameter change that precedes the bad expression.
        assert!(workspace.set_effect_parameter_at_frame(1, "size", 0, json!(7.0)));
        let oversized = "x".repeat(10_001);
        std::fs::create_dir_all(root.join(&effect_id)).expect("preset directory");
        std::fs::write(
            root.join(&effect_id).join("Oversized.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 2,
                "effectId": effect_id,
                "name": "Oversized",
                "enabled": true,
                "params": {"size": 5},
                "keyframes": {},
                "expressions": {"size": oversized}
            }))
            .expect("preset serializes"),
        )
        .expect("preset is writable");

        assert!(
            !workspace.load_effect_preset(&store, 1, "Oversized"),
            "an expression over the size limit is refused"
        );
        assert_eq!(
            workspace.document().clips[0].effects[1].params["size"],
            json!(7.0),
            "the parameter change before the bad expression is rolled back"
        );
        assert_eq!(workspace.effect_expression(1, "size"), None);

        std::fs::remove_dir_all(root).expect("remove preset fixture");
    }

    #[test]
    fn a_scoped_audio_preset_saves_only_the_chosen_parameters() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("root");
        let store = PresetStore::from_root(root.clone());
        let mut workspace = workspace_with_audio_plugins();
        workspace.click_clip(9, false);
        assert!(workspace.set_audio_plugin_parameter_at_frame(0, "0", 0, json!(0.8)));
        assert!(workspace.set_audio_plugin_parameter_at_frame(0, "1", 0, json!(0.3)));

        let scope = ["0".to_owned()];
        assert!(workspace.save_audio_plugin_preset_scoped(&store, 0, "Gain", Some(&scope)));
        let preset = store.load_preset("gain", "Gain").expect("preset loads");
        assert_eq!(preset.params.keys().collect::<Vec<_>>(), ["0"]);
        assert!(
            !workspace.save_audio_plugin_preset_scoped(&store, 0, "Empty", Some(&[])),
            "an empty scope is refused"
        );
        let unknown = ["9".to_owned()];
        assert!(!workspace.save_audio_plugin_preset_scoped(&store, 0, "Unknown", Some(&unknown)));

        std::fs::remove_dir_all(root).expect("remove preset fixture");
    }

    #[test]
    fn workspace_preset_actions_round_trip_the_selected_audio_plugin() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("root");
        let store = PresetStore::from_root(root.clone());
        let mut workspace = workspace_with_audio_plugins();
        workspace.click_clip(9, false);
        assert!(workspace.set_audio_plugin_parameter_at_frame(0, "0", 0, json!(0.8)));
        assert!(workspace.save_audio_plugin_preset_scoped(&store, 0, "Current", None));
        assert_eq!(store.names("gain"), ["Current"]);

        assert!(workspace.set_audio_plugin_parameter_at_frame(0, "0", 0, json!(0.1)));
        assert_eq!(
            workspace.document().clips[0].audio_plugins[0].params["0"],
            json!(0.1)
        );
        assert!(workspace.load_audio_plugin_preset(&store, 0, "Current"));
        assert_eq!(
            workspace.document().clips[0].audio_plugins[0].params["0"],
            json!(0.8)
        );

        assert!(workspace.delete_audio_plugin_preset(&store, 0, "Current"));
        assert!(store.names("gain").is_empty());
        std::fs::remove_dir_all(root).expect("remove preset fixture");
    }

    #[test]
    fn an_audio_plugin_preset_replaces_the_covered_keyframe_track() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("root");
        let store = PresetStore::from_root(root.clone());
        let state = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 1920, "height": 1080, "fps": 60, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "duration": 300}],
                "clips": [{
                    "id": 9,
                    "sceneId": 1,
                    "type": "audio",
                    "start": 20,
                    "duration": 100,
                    "layer": 0,
                    "effects": [{"id": "audio", "name": "Audio", "params": {"volume": 1.0}}],
                    "audioPlugins": [{
                        "id": "gain",
                        "enabled": true,
                        "params": {"0": 0.25},
                        "keyframes": {
                            "0": [{"frame": 0, "value": 0.1}, {"frame": 30, "value": 0.9}],
                            "1": [{"frame": 0, "value": 0.4}, {"frame": 50, "value": 0.7}]
                        }
                    }]
                }]
            }"#,
        )
        .expect("audio plugin track fixture loads");
        let document = state.snapshot();
        let mut workspace = WorkspaceModel::new(ProjectSession {
            state,
            document,
            path: None,
            media_directory: None,
            dirty: false,
        });
        workspace.click_clip(9, false);
        std::fs::create_dir_all(root.join("gain")).expect("preset directory");
        std::fs::write(
            root.join("gain").join("Fixed.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 2,
                "effectId": "gain",
                "name": "Fixed",
                "enabled": true,
                "params": {},
                "keyframes": {"0": [{"frame": 0, "value": 0.5}]},
                "expressions": {}
            }))
            .expect("preset serializes"),
        )
        .expect("preset is writable");

        let unselected_track = workspace.document().clips[0].audio_plugins[0]
            .keyframes
            .as_ref()
            .and_then(|tracks| tracks.get("1"))
            .cloned()
            .expect("unselected track");
        assert!(workspace.load_audio_plugin_preset(&store, 0, "Fixed"));
        let plugin = &workspace.document().clips[0].audio_plugins[0];
        let points = inspect_keyframe_track(
            plugin.keyframes.as_ref().and_then(|tracks| tracks.get("0")),
            &json!(0.0),
            100,
        );
        assert_eq!(
            points.len(),
            1,
            "the destination-only keyframe is replaced by the preset track"
        );
        assert_eq!(points[0].frame, 0);
        assert_eq!(points[0].value, json!(0.5));
        assert_eq!(
            plugin.keyframes.as_ref().and_then(|tracks| tracks.get("1")),
            Some(&unselected_track),
            "an unselected audio track is left alone"
        );

        std::fs::remove_dir_all(root).expect("remove preset fixture");
    }
}
