//! Frontend behavior regression tests.

#[test]
fn clearing_a_shortcut_disables_it_instead_of_restoring_the_default() {
    let settings = serde_json::json!({"file.save": "", "file.open": "Alt+O"});
    let resolve = |key| crate::shortcuts::configured_shortcut(Some(&settings), key, "Ctrl+S");
    assert_eq!(resolve("file.save"), "");
    assert_eq!(resolve("file.open"), "Alt+O");
    assert_eq!(resolve("file.new"), "Ctrl+S");
    assert_eq!(
        crate::shortcuts::native_shortcut(resolve("file.save")),
        slint::Keys::default()
    );
}

#[test]
fn switching_projects_restores_each_timeline_view_without_carrying_a_pan() {
    use std::cell::RefCell;
    use std::rc::Rc;

    i_slint_backend_testing::init_no_event_loop();
    let main = crate::MainWindow::new().expect("preview window");
    let timeline = crate::TimelineWindow::new().expect("timeline window");
    let model = Rc::new(RefCell::new(freya_nle_app::ApplicationModel::default()));
    {
        let model = model.clone();
        timeline.on_timeline_view_changed(move |pixels, viewport_x, viewport_y| {
            model
                .borrow_mut()
                .remember_timeline_view(pixels, viewport_x, viewport_y);
        });
    }
    model
        .borrow_mut()
        .create_project(freya_nle_app::ProjectDefaults::default());
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    assert_eq!(timeline.get_pixels_per_frame(), 1.0);
    assert_eq!(timeline.get_viewport_x(), 0.0);
    // The timeline reports user pans/zooms through this callback; Rust keeps
    // the value with the active project.
    timeline.invoke_timeline_view_changed(1.75, -820.0, -64.0);
    assert_eq!(
        model.borrow().current_timeline_view(),
        Some(freya_nle_app::TimelineViewState {
            pixels_per_frame: 1.75,
            viewport_x: -820.0,
            viewport_y: -64.0,
        })
    );

    // Selecting a new short tab must start at its own origin and zoom instead
    // of inheriting the long project's scroll offset.
    model
        .borrow_mut()
        .create_project(freya_nle_app::ProjectDefaults::default());
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    assert_eq!(timeline.get_pixels_per_frame(), 1.0);
    assert_eq!(timeline.get_viewport_x(), 0.0);
    assert_eq!(timeline.get_viewport_y(), 0.0);
    timeline.invoke_timeline_view_changed(0.5, -10.0, 0.0);

    // Returning restores both the zoom and the pan of that project.
    assert!(model.borrow_mut().select_project(0));
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    assert_eq!(timeline.get_pixels_per_frame(), 1.75);
    assert_eq!(timeline.get_viewport_x(), -820.0);
    assert_eq!(timeline.get_viewport_y(), -64.0);
    assert!(model.borrow_mut().select_project(1));
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    assert_eq!(timeline.get_pixels_per_frame(), 0.5);
    assert_eq!(timeline.get_viewport_x(), -10.0);
    assert_eq!(timeline.get_viewport_y(), 0.0);
}

#[test]
fn an_overflowing_project_strip_reveals_the_new_active_tab() {
    use slint::ComponentHandle;

    i_slint_backend_testing::init_no_event_loop();
    let main = crate::MainWindow::new().expect("preview window");
    main.window().set_size(slint::PhysicalSize::new(640, 400));
    let tabs = (0..6)
        .map(|index| crate::ProjectTabData {
            name: format!("Project {}", index + 1).into(),
            dirty: false,
        })
        .collect::<Vec<_>>();
    main.set_project_tabs(slint::ModelRc::new(slint::VecModel::from(tabs)));
    main.set_current_project(0);
    main.show().expect("show preview");
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(16));
    assert_eq!(main.get_project_tab_viewport_offset(), 0.0);

    // The sixth tab sits past the 640px strip's right edge; selecting it must
    // scroll the strip left rather than leaving the active project hidden.
    main.set_current_project(5);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(16));
    assert!(
        main.get_project_tab_viewport_offset() < -60.0,
        "selected tab should be scrolled into view, offset was {}",
        main.get_project_tab_viewport_offset()
    );

    // Selecting the first tab brings the strip back to its origin.
    main.set_current_project(0);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(16));
    assert_eq!(main.get_project_tab_viewport_offset(), 0.0);
}

#[test]
fn choosing_an_editor_layout_leaves_the_merged_workspace() {
    use slint::ComponentHandle;

    i_slint_backend_testing::init_no_event_loop();
    let main = crate::MainWindow::new().expect("preview window");
    let timeline = crate::TimelineWindow::new().expect("timeline window");
    timeline.show().expect("show timeline");
    timeline.set_preview_visible(true);
    crate::lifecycle::sync_workspace_presentation(&main, &timeline);
    assert!(main.get_merged_workspace());
    assert!(!main.window().is_visible());
    assert!(timeline.get_preview_visible());

    // Editing, animation and audio layouts all separate the preview, so they
    // must clear the inline preview and the menu's merged state together.
    assert!(crate::lifecycle::leave_merged_workspace_for_editor_layout(
        &main, &timeline
    ));
    assert!(!timeline.get_preview_visible());
    assert!(!main.get_merged_workspace());
    assert!(main.window().is_visible());
    assert!(
        !crate::lifecycle::leave_merged_workspace_for_editor_layout(&main, &timeline),
        "an already separate workspace needs no mode change"
    );
}

#[test]
fn merging_restores_the_requested_preview_height_after_a_short_start() {
    use slint::ComponentHandle;

    i_slint_backend_testing::init_no_event_loop();
    let main = crate::MainWindow::new().expect("preview window");
    let timeline = crate::TimelineWindow::new().expect("timeline window");
    timeline
        .window()
        .set_size(slint::PhysicalSize::new(1280, 332));
    timeline.show().expect("show timeline");
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(16));
    let temp = tempfile::tempdir().expect("temporary settings folder");
    let (settings, _) = freya_nle_app::settings::SettingsStore::load_from(
        temp.path().join("settings.json"),
        serde_json::Map::new(),
    );
    let requested = crate::settings::preview_pane_height(&settings);
    assert_eq!(requested, 320);
    timeline.set_preview_pane_height(requested as f32);
    // In a short separate timeline only the visible pane is clamped.
    assert_eq!(timeline.get_visible_preview_height(), 120.0);
    assert_eq!(timeline.get_preview_pane_height(), 320.0);

    // Merging grows the timeline to the merged minimum, which must reveal the
    // remembered pane height rather than leave the startup 120px sliver.
    timeline.set_preview_visible(true);
    crate::lifecycle::sync_workspace_presentation(&main, &timeline);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(16));
    let visible = timeline.get_visible_preview_height();
    assert!(
        visible >= 220.0,
        "visible {visible}, window {:?}, requested {}",
        timeline.window().size(),
        timeline.get_preview_pane_height()
    );
    assert_eq!(timeline.get_preview_pane_height(), 320.0);
}

#[test]
fn workspace_presets_keep_window_origins_on_the_current_monitor() {
    for screen in [
        WindowGeometry::new(-1920, 0, 1920, 1000),
        WindowGeometry::new(20, 40, 800, 600),
    ] {
        for mode in ["editing", "animation", "audio"] {
            for window in crate::lifecycle::editor_layout(screen, mode) {
                assert!(window.x >= screen.x && window.y >= screen.y);
                assert!(window.x + window.width <= screen.x + screen.width);
                assert!(window.y + window.height <= screen.y + screen.height);
            }
        }
    }
}

/// A layout is computed in the logical pixels of the monitor the command came
/// from, but Slint applies `LogicalSize` with the scale of the window being
/// moved. Handing it physical pixels instead keeps one coordinate space, so a
/// window landing on a 2x display is the same size in points as on the 1x one it
/// was laid out for.
#[test]
fn a_layout_crosses_a_scale_change_in_one_coordinate_space() {
    let geometry = WindowGeometry::new(-1712, 36, 1680, 900);

    let (position, size) = crate::lifecycle::physical_geometry(geometry, 1.0);
    assert_eq!(position.x, -1712);
    assert_eq!(position.y, 36);
    assert_eq!(size.width, 1680);
    assert_eq!(size.height, 900);

    // A Retina monitor doubles both, which is exactly what the window reports
    // back as its physical size.
    let (position, size) = crate::lifecycle::physical_geometry(geometry, 2.0);
    assert_eq!(position.x, -3424);
    assert_eq!(position.y, 72);
    assert_eq!(size.width, 3360);
    assert_eq!(size.height, 1800);
    // Rounding never collapses a window to nothing.
    let (_, size) = crate::lifecycle::physical_geometry(WindowGeometry::new(0, 0, 1, 1), 0.5);
    assert!(size.width >= 1 && size.height >= 1);
}

/// A saved layout is captured in the same space a restored one is applied in, so
/// the two have to undo each other exactly. `capture_at` reads a window's
/// physical pixels back through the reference scale, and this pins that the
/// conversion `physical_geometry` applies is inverted by it.
#[test]
fn a_saved_layout_round_trips_through_the_reference_scale() {
    let geometry = WindowGeometry::new(-1712, 36, 1680, 900);
    for scale in [1.0_f32, 2.0, 1.5] {
        let (position, size) = crate::lifecycle::physical_geometry(geometry, scale);
        let logical_position = position.to_logical(scale);
        let logical_size = size.to_logical(scale);
        assert_eq!(logical_position.x.round() as i32, geometry.x, "at {scale}");
        assert_eq!(logical_position.y.round() as i32, geometry.y, "at {scale}");
        assert_eq!(
            logical_size.width.round() as i32,
            geometry.width,
            "at {scale}"
        );
        assert_eq!(
            logical_size.height.round() as i32,
            geometry.height,
            "at {scale}"
        );
    }
}

#[test]
fn screen_recovery_moves_only_fully_off_screen_windows() {
    let screen = WindowGeometry::new(0, 0, 1000, 800);
    let fallback = WindowGeometry::new(20, 30, 400, 300);
    assert!(
        crate::lifecycle::recover_window_geometry(
            WindowGeometry::new(900, 100, 300, 300),
            screen,
            fallback,
        )
        .is_none()
    );
    let recovered = crate::lifecycle::recover_window_geometry(
        WindowGeometry::new(1400, 100, 300, 300),
        screen,
        fallback,
    )
    .expect("off-screen window should be recovered");
    assert_eq!(recovered.x, fallback.x);
    assert_eq!(recovered.y, fallback.y);
    assert_eq!((recovered.width, recovered.height), (300, 300));
}

#[test]
fn shortcut_recording_and_conflicts_preserve_special_keys() {
    use crate::shortcuts::{record_shortcut, validate_shortcuts};
    let input = ShortcutInput {
        repeat: false,
        text: "+".into(),
        alt: false,
        control: true,
        shift: true,
        meta: false,
    };
    assert_eq!(record_shortcut(input).as_deref(), Some("Ctrl++"));
    assert!(validate_shortcuts(&["Ctrl++".into(), "Ctrl+Shift++".into()]).is_err());
    assert!(validate_shortcuts(&["Ctrl+Q".into(), "Ctrl+q".into()]).is_err());
    assert!(validate_shortcuts(&["UnknownModifier+A".into()]).is_err());
    assert!(validate_shortcuts(&["".into(), "".into(), "Ctrl+A".into()]).is_ok());
    assert!(
        validate_shortcuts(
            &SYSTEM_SHORTCUT_ROWS
                .iter()
                .map(|(_, value)| value.to_string())
                .collect::<Vec<_>>()
        )
        .is_ok()
    );
}

#[test]
fn native_menu_shortcuts_match_the_configured_parser() {
    assert_eq!(
        crate::shortcuts::native_shortcut("Ctrl+S"),
        slint::Keys::from_parts(["Control", "s"]).unwrap()
    );
    assert_eq!(
        crate::shortcuts::native_shortcut("Ctrl++"),
        slint::Keys::from_parts(["Control", "Shift?", "+"]).unwrap()
    );
    assert_eq!(
        crate::shortcuts::native_shortcut("F3"),
        slint::Keys::from_parts(["F3"]).unwrap()
    );
    assert_eq!(
        crate::shortcuts::native_shortcut(""),
        slint::Keys::default()
    );
    assert_eq!(
        crate::shortcuts::native_shortcut("Ctrl+Unknown"),
        slint::Keys::default()
    );
}

use crate::dialogs::{
    WindowGeometry, filtered_font_families, format_qt_color, parse_qt_color, qt_file_filters,
};
use crate::easing::{
    easing_catalog_rows, easing_label, easing_name_at, easing_options, easing_preview_path,
    easing_tangent_path, parameter_easing_label,
};
use crate::export::{export_workspace_for_frame, selected_codec, selected_codec_index};
use crate::lifecycle::{RecentProject, merge_recent_project, recent_projects_from_value};
use crate::localization::{CURRENT_UI_LANGUAGE, UiLanguage};
use crate::localization::{localized_effect_metadata, ui_language_from_locale};
use crate::object_settings::{
    is_same_parameter_row, object_settings_rows, parameter_row_updates,
    timeline_context_catalog_categories, timeline_context_catalog_items,
};
use crate::playback::{
    PreviewSourceKey, audio_queue_lead_frames, preview_needs_decoder_reset,
    samples_for_timeline_frame, scene_fps, stereo_levels,
};
use crate::projection::{
    frame_counter_text, mark_label, mark_timecode, scene_frame_rate, scene_resolution_text,
    speed_multiplier_text, timeline_clip_style,
};
use crate::settings::{
    SYSTEM_AUDIO_BLOCK_SIZES, SYSTEM_EXPORT_AUDIO_CODECS, SYSTEM_EXPORT_VIDEO_CODECS,
    SYSTEM_PLUGIN_FORMATS, SYSTEM_PREVIEW_RENDER_SCALES, SYSTEM_SHORTCUT_ROWS, SYSTEM_THEME_VALUES,
    SYSTEM_UI_LANGUAGE_VALUES, choice_f64, choice_i32, choice_str, plugin_paths_value,
};
use crate::shortcuts::{
    ShortcutInput, ShortcutModifierGate, TimelineScrollInput, parse_shortcut,
    plan_timeline_scroll_with, scale_to_zoom_percent, shortcut_matches, zoom_percent_to_scale,
};
use freya_nle_app::audio_plugin::AudioPluginCatalog;
use freya_nle_app::easing::BezierCurve;
use freya_nle_app::effect_catalog::EffectCatalog;
use freya_nle_app::object_settings::{ObjectControl, ObjectSettings, keyframe_interpolation_names};
use freya_nle_app::{ApplicationModel, ProjectDefaults, ProjectSession};
use serde_json::json;
use slint::Model;
use slint::platform::Key;

use freya_nle_app::object_settings::{
    AudioPluginSettings, KeyframePoint, ObjectControlKind, ObjectControlOption, ObjectEffect,
};

#[test]
fn playback_audio_frame_sizes_follow_the_timeline_rate() {
    assert_eq!(samples_for_timeline_frame(0, 60.0, 48_000, 1.0), Some(800));
    assert_eq!(samples_for_timeline_frame(0, 60.0, 48_000, 2.0), Some(400));
    assert_eq!(
        samples_for_timeline_frame(0, 60.0, 48_000, 0.5),
        Some(1_600)
    );
    assert_eq!(samples_for_timeline_frame(-1, 60.0, 48_000, 1.0), None);
    assert_eq!(samples_for_timeline_frame(0, 0.0, 48_000, 1.0), None);
    assert_eq!(samples_for_timeline_frame(0, 60.0, 0, 1.0), None);
    assert_eq!(samples_for_timeline_frame(0, 60.0, 48_000, 0.0), None);
}

#[test]
fn preview_decoder_is_reset_only_when_the_project_changes() {
    let key = |project_instance_id, document_revision| PreviewSourceKey {
        project_instance_id,
        document_revision,
        project_path: None,
    };
    assert!(preview_needs_decoder_reset(None, &key(1, 1)));
    // A drag bumps the revision every tick; the decoder must keep working.
    assert!(!preview_needs_decoder_reset(Some(&key(1, 1)), &key(1, 2)));
    assert!(preview_needs_decoder_reset(Some(&key(1, 2)), &key(2, 2)));
}

#[test]
fn audio_queue_lead_matches_the_buffered_transport_duration() {
    assert_eq!(audio_queue_lead_frames(60.0, 1.0, 6_000, 48_000), 8);
    assert_eq!(audio_queue_lead_frames(60.0, 2.0, 6_000, 48_000), 15);
    assert_eq!(audio_queue_lead_frames(240.0, 4.0, 6_000, 48_000), 120);
    assert_eq!(audio_queue_lead_frames(60.0, 1.0, 6_000, 0), 1);
}

#[test]
fn audio_timing_uses_scene_fps_with_a_project_fallback() {
    let mut project = ProjectSession::blank_with(ProjectDefaults {
        fps: 24.0,
        ..ProjectDefaults::default()
    });
    project.document.scenes[0].fps = 120.0;

    assert_eq!(scene_fps(&project.document, 1), 120.0);
    assert_eq!(scene_fps(&project.document, 999), 24.0);

    project.document.scenes[0].fps = 0.0;
    assert_eq!(scene_fps(&project.document, 1), 1.0);
}

#[test]
fn stereo_meter_reports_independent_peak_and_rms_levels() {
    let levels = stereo_levels(&[0.5, -1.0, -0.5, 0.0, 0.75]);
    assert_eq!(levels[0], 0.5);
    assert_eq!(levels[1], 1.0);
    assert!((levels[2] - 0.5).abs() < f32::EPSILON);
    assert!((levels[3] - (0.5_f32).sqrt()).abs() < f32::EPSILON);
    assert_eq!(stereo_levels(&[]), [0.0; 4]);
}

#[test]
fn recent_projects_parse_qt_entries_and_respect_the_configured_limit() {
    let value = json!([
        {"name":"One","path":"C:/projects/one.aviqtl","width":1920,"height":1080,"fps":60.0},
        {"name":"","path":"C:/projects/two.aviqtl","width":1280,"height":720,"fps":30.0},
        {"name":"Invalid","path":""}
    ]);

    let recent = recent_projects_from_value(Some(&value), 2);
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].name, "One");
    assert_eq!(recent[1].name, "two.aviqtl");
    assert_eq!(recent[1].fps, 30.0);
}

#[test]
fn recent_project_paths_preserve_surrounding_whitespace() {
    let value = json!([
        {"path":"  C:/projects/with-space.aviqtl  "},
        {"path":" \t "}
    ]);

    let recent = recent_projects_from_value(Some(&value), 10);

    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].path, "  C:/projects/with-space.aviqtl  ");
}

#[test]
fn recent_project_updates_move_duplicates_to_the_front_atomically() {
    let one = RecentProject {
        name: "One".to_owned(),
        path: "one.aviqtl".to_owned(),
        width: 1920,
        height: 1080,
        fps: 60.0,
    };
    let two = RecentProject {
        name: "Two".to_owned(),
        path: "two.aviqtl".to_owned(),
        width: 1280,
        height: 720,
        fps: 30.0,
    };
    let updated = merge_recent_project(vec![one.clone(), two.clone()], two.clone(), 2);

    assert_eq!(updated, [two, one]);
}

#[test]
fn window_geometry_uses_qt_keys_and_clamps_invalid_sizes() {
    let fallback = WindowGeometry::new(100, 200, 640, 480);
    let value = json!({
        "x": -120,
        "y": 45,
        "width": 1280,
        "height": 720,
        "maximized": true
    });
    assert_eq!(
        WindowGeometry::from_value(Some(&value), fallback),
        WindowGeometry {
            x: -120,
            y: 45,
            width: 1280,
            height: 720,
            maximized: true,
        }
    );

    let invalid = json!({"width": 0, "height": -5});
    assert_eq!(
        WindowGeometry::from_value(Some(&invalid), fallback),
        WindowGeometry {
            width: 1,
            height: 1,
            ..fallback
        }
    );
    assert_eq!(WindowGeometry::from_value(None, fallback), fallback);
}

#[test]
fn system_settings_choices_and_plugin_paths_match_the_qt_schema() {
    assert_eq!(choice_str(&SYSTEM_THEME_VALUES, 2, 0), "System");
    assert_eq!(
        choice_str(&SYSTEM_UI_LANGUAGE_VALUES, 2, 0),
        "SimplifiedChinese"
    );
    assert_eq!(choice_str(&SYSTEM_EXPORT_VIDEO_CODECS, 1, 2), "hevc_vaapi");
    assert_eq!(choice_str(&SYSTEM_EXPORT_AUDIO_CODECS, 1, 0), "opus");
    assert_eq!(choice_i32(&SYSTEM_AUDIO_BLOCK_SIZES, 5, 4), 8192);
    assert_eq!(choice_f64(&SYSTEM_PREVIEW_RENDER_SCALES, 3, 0), 0.25);
    assert_eq!(choice_str(&SYSTEM_THEME_VALUES, -1, 0), "Dark");
    assert_eq!(choice_i32(&SYSTEM_AUDIO_BLOCK_SIZES, 99, 4), 4096);
    assert_eq!(
        plugin_paths_value(" /plugins/one \n\n/plugins/two "),
        json!(["/plugins/one", "/plugins/two"])
    );
    assert_eq!(SYSTEM_PLUGIN_FORMATS.len(), 9);
    assert_eq!(SYSTEM_SHORTCUT_ROWS.len(), 38);
}

#[test]
fn mark_menu_accelerators_point_at_the_mark_rows() {
    // The menu bars read accelerators by index, so the rows appended for marks
    // must stay at the indices both windows use.
    assert_eq!(SYSTEM_SHORTCUT_ROWS[34].0, "timeline.toggleMark");
    assert_eq!(SYSTEM_SHORTCUT_ROWS[35].0, "timeline.markNote");
    assert_eq!(SYSTEM_SHORTCUT_ROWS[36].0, "timeline.nextMark");
    assert_eq!(SYSTEM_SHORTCUT_ROWS[37].0, "timeline.previousMark");
}

#[test]
fn ui_locale_selection_uses_english_as_the_fallback() {
    assert_eq!(
        ui_language_from_locale("zh-CN"),
        UiLanguage::SimplifiedChinese
    );
    assert_eq!(
        ui_language_from_locale("zh_Hans_CN.UTF-8"),
        UiLanguage::SimplifiedChinese
    );
    assert_eq!(ui_language_from_locale("ja-JP"), UiLanguage::Japanese);
    assert_eq!(ui_language_from_locale("en-US"), UiLanguage::English);
    assert_eq!(ui_language_from_locale("fr-FR"), UiLanguage::English);
    assert_eq!(ui_language_from_locale(""), UiLanguage::English);
}

#[test]
fn effect_metadata_follows_the_selected_ui_language() {
    CURRENT_UI_LANGUAGE.with(|language| language.set(UiLanguage::English));
    assert_eq!(localized_effect_metadata("テキスト"), "Text");
    assert_eq!(localized_effect_metadata("変形/クロップ"), "Transform/Crop");
    assert_eq!(localized_effect_metadata("標準描画"), "Standard Drawing");
    assert_eq!(localized_effect_metadata("拡大率"), "Scale");
    assert_eq!(localized_effect_metadata("X軸回転"), "X Rotation");
    assert_eq!(localized_effect_metadata("中心X"), "Center X");
    assert_eq!(localized_effect_metadata("不透明度"), "Opacity");
    assert_eq!(localized_effect_metadata("合成モード"), "Blend Mode");
    assert_eq!(localized_effect_metadata("通常"), "Normal");

    CURRENT_UI_LANGUAGE.with(|language| language.set(UiLanguage::SimplifiedChinese));
    assert_eq!(localized_effect_metadata("テキスト"), "文本");
    assert_eq!(localized_effect_metadata("変形/クロップ"), "变形/裁剪");
    assert_eq!(localized_effect_metadata("標準描画"), "标准绘制");
    assert_eq!(localized_effect_metadata("拡大率"), "缩放率");
    assert_eq!(localized_effect_metadata("X軸回転"), "X 轴旋转");
    assert_eq!(localized_effect_metadata("中心X"), "中心 X");
    assert_eq!(localized_effect_metadata("不透明度"), "不透明度");
    assert_eq!(localized_effect_metadata("合成モード"), "混合模式");
    assert_eq!(localized_effect_metadata("通常"), "正常");

    CURRENT_UI_LANGUAGE.with(|language| language.set(UiLanguage::Japanese));
    assert_eq!(localized_effect_metadata("テキスト"), "テキスト");
    assert_eq!(localized_effect_metadata("変形/クロップ"), "変形/クロップ");
    assert_eq!(localized_effect_metadata("標準描画"), "標準描画");
}

#[test]
fn animation_button_distinguishes_static_and_keyframed_parameters() {
    CURRENT_UI_LANGUAGE.with(|language| language.set(UiLanguage::English));
    assert_eq!(parameter_easing_label(false, "linear"), "");
    assert_eq!(parameter_easing_label(true, "constant"), "No movement");
    assert_eq!(parameter_easing_label(true, "linear"), "Linear");

    CURRENT_UI_LANGUAGE.with(|language| language.set(UiLanguage::SimplifiedChinese));
    assert_eq!(parameter_easing_label(true, "linear"), "线性");

    CURRENT_UI_LANGUAGE.with(|language| language.set(UiLanguage::Japanese));
    assert_eq!(parameter_easing_label(true, "linear"), "直線");
}

#[test]
fn searchable_context_catalog_preserves_qt_category_paths() {
    let (catalog, _) = EffectCatalog::load();
    let items =
        timeline_context_catalog_items(&catalog, &AudioPluginCatalog::default(), "clipping", 1);
    let clipping = items
        .iter()
        .find(|item| item.id.as_str() == "clipping")
        .expect("clipping effect remains searchable by technical id");
    assert!(clipping.categories.as_str().contains("Transform/Crop"));
}

#[test]
fn context_effect_menu_groups_into_qt_category_submenus() {
    // Qt's buildEffectMenu nests one submenu per category; the Slint port used to
    // flatten the same items into a single list with slash-prefixed labels.
    let (catalog, _) = EffectCatalog::load();
    let categories =
        timeline_context_catalog_categories(&catalog, &AudioPluginCatalog::default(), 1);
    assert!(!categories.is_empty(), "effect categories exist");
    let total: usize = categories.iter().map(|group| group.items.row_count()).sum();
    let flat = timeline_context_catalog_items(&catalog, &AudioPluginCatalog::default(), "", 1);
    assert_eq!(
        total,
        flat.len(),
        "category groups partition the flat catalog"
    );
    assert!(
        categories.iter().all(|group| group.items.row_count() > 0),
        "no empty submenu is emitted"
    );

    // Audio plugins group by their host category the way buildAudioPluginMenu does.
    let audio = timeline_context_catalog_categories(
        &EffectCatalog::load().0,
        &AudioPluginCatalog::default(),
        2,
    );
    assert!(
        audio.is_empty(),
        "no plugins are discovered in a clean scan"
    );

    // The timeline-background menu keeps its own object categories untouched.
    assert!(
        timeline_context_catalog_categories(&catalog, &AudioPluginCatalog::default(), 0).is_empty(),
        "object insertion stays on the nested object model"
    );
}

#[test]
fn codec_selection_matches_the_qt_fallback_contract() {
    let codecs = vec!["libx264".to_owned(), "libx265".to_owned()];
    assert_eq!(selected_codec_index(&codecs, "libx265"), 1);
    assert_eq!(selected_codec_index(&codecs, "missing"), 0);
    assert_eq!(selected_codec_index(&[], "libx264"), -1);
    assert_eq!(selected_codec(&codecs, 1, "fallback"), "libx265");
    assert_eq!(selected_codec(&codecs, -1, "fallback"), "fallback");
    assert_eq!(selected_codec(&codecs, 9, "fallback"), "fallback");
}

#[test]
fn export_frame_gate_rejects_a_project_tab_change() {
    let mut model = ApplicationModel::default();
    model.create_project(ProjectDefaults::default());
    let export_project = model
        .current_project_instance_id()
        .expect("first project exists");
    model.create_project(ProjectDefaults::default());

    let error = match export_workspace_for_frame(&mut model, export_project) {
        Ok(_) => panic!("another project must not render the active export frame"),
        Err(error) => error,
    };
    assert_eq!(
        error,
        "Frame render error: project tab changed during export"
    );
    assert!(model.select_project(0));
    assert!(export_workspace_for_frame(&mut model, export_project).is_ok());
}

#[test]
fn shortcut_parser_preserves_qt_cross_platform_names_and_punctuation() {
    let undo = parse_shortcut("Ctrl+Shift+Z").expect("undo shortcut parses");
    assert!(undo.control);
    assert!(undo.shift);
    assert_eq!(undo.text, "z");

    let settings = parse_shortcut("Alt+Enter").expect("settings shortcut parses");
    assert!(settings.alt);
    assert_eq!(settings.text, char::from(Key::Return).to_string());

    let zoom = parse_shortcut("Ctrl++").expect("plus shortcut parses");
    assert!(zoom.control);
    assert!(zoom.ignore_shift);
    assert_eq!(zoom.text, "+");
    assert!(parse_shortcut("Ctrl+UnknownKey").is_none());
}

#[test]
fn shortcut_matching_uses_the_platform_accelerator_modifier() {
    // What the backend reports for Control on Windows and Linux, and for Command
    // on macOS, where the Command key arrives in the meta bit.
    let control_save = ShortcutInput {
        repeat: false,
        text: "s".to_owned(),
        alt: false,
        control: true,
        shift: false,
        meta: false,
    };
    assert!(shortcut_matches("Ctrl+S", &control_save));
    assert!(shortcut_matches("Control+S", &control_save));
    assert!(shortcut_matches("Command+S", &control_save));
    assert!(!shortcut_matches("Alt+S", &control_save));
    assert!(!shortcut_matches("Ctrl+Shift+S", &control_save));

    // Case is carried by the modifier bits, not by the character.
    let shifted = ShortcutInput {
        repeat: false,
        text: "S".to_owned(),
        shift: true,
        ..control_save.clone()
    };
    assert!(shortcut_matches("Ctrl+Shift+S", &shifted));
}

#[test]
fn macos_command_matches_the_ctrl_bindings_and_keeps_ctrl_working() {
    let command_save = ShortcutInput {
        repeat: false,
        text: "s".to_owned(),
        alt: false,
        control: false,
        shift: false,
        meta: true,
    };
    if cfg!(target_os = "macos") {
        // Every default ships as "Ctrl+...", the menu renders it as Command, and
        // the backend reports the Command key through the meta bit.
        assert!(shortcut_matches("Ctrl+S", &command_save));
        assert!(shortcut_matches("Cmd+S", &command_save));
        assert!(shortcut_matches("Meta+S", &command_save));
        // The AviUtl habit keeps working: Control is the accelerator as well.
        let physical_control = ShortcutInput {
            repeat: false,
            control: true,
            meta: false,
            ..command_save.clone()
        };
        assert!(shortcut_matches("Ctrl+S", &physical_control));
    } else {
        // Elsewhere meta is the platform key and stays separate from Control.
        assert!(!shortcut_matches("Ctrl+S", &command_save));
        assert!(shortcut_matches("Meta+S", &command_save));
    }
}

#[test]
fn a_control_character_answers_the_letter_it_stands_for() {
    // Backends that follow the terminal convention report `^Z` as `\u{1a}`
    // while Control is held.
    let control_z = ShortcutInput {
        repeat: false,
        text: "\u{1a}".to_owned(),
        alt: false,
        control: true,
        shift: false,
        meta: false,
    };
    assert!(shortcut_matches("Ctrl+Z", &control_z));
    assert!(!shortcut_matches("Ctrl+Y", &control_z));

    // Without Control the same character is just a character, not a binding.
    let bare = ShortcutInput {
        repeat: false,
        control: false,
        ..control_z.clone()
    };
    assert!(!shortcut_matches("Ctrl+Z", &bare));
}

#[test]
fn a_bare_modifier_press_is_not_the_control_letter_its_code_names() {
    let command = ShortcutInput {
        repeat: false,
        text: "\u{0011}".to_owned(),
        alt: false,
        control: true,
        shift: false,
        meta: false,
    };
    let mut gate = ShortcutModifierGate::default();
    assert!(gate.suppress_modifier_press(&command));

    // With the modifier held, the next press is the letter of the chord. A
    // terminal-style backend may still report it as the control character.
    let chord = ShortcutInput {
        repeat: false,
        text: "\u{0011}".to_owned(),
        ..command.clone()
    };
    assert!(!gate.suppress_modifier_press(&chord));
    assert!(shortcut_matches("Ctrl+Q", &chord));

    // Auto-repeat of the held modifier is the modifier again, not a letter.
    let repeat = ShortcutInput {
        repeat: true,
        ..chord.clone()
    };
    assert!(gate.suppress_modifier_press(&repeat));

    // Releasing the modifier starts the next press from rest again.
    gate.note_release(false, false, false, false);
    assert!(gate.suppress_modifier_press(&command));
    assert!(gate.suppress_modifier_press(&ShortcutInput {
        repeat: true,
        ..command.clone()
    }));

    // On macOS a Command chord arrives as the literal letter, not a control
    // character; it must still match after the modifier press was ignored.
    let letter_q = ShortcutInput {
        text: "q".to_owned(),
        ..command.clone()
    };
    let mut gate = ShortcutModifierGate::default();
    assert!(gate.suppress_modifier_press(&command));
    assert!(!gate.suppress_modifier_press(&letter_q));
    assert!(shortcut_matches("Ctrl+Q", &letter_q));
}

#[test]
fn recording_a_command_shortcut_on_macos_keeps_the_ctrl_spelling() {
    use crate::shortcuts::record_shortcut;
    let recorded = record_shortcut(ShortcutInput {
        repeat: false,
        text: "s".to_owned(),
        alt: false,
        control: false,
        shift: false,
        meta: true,
    });
    if cfg!(target_os = "macos") {
        assert_eq!(recorded.as_deref(), Some("Ctrl+S"));
        // The recorded spelling immediately answers the Command key again.
        assert!(shortcut_matches(
            recorded.as_deref().expect("recorded"),
            &ShortcutInput {
                repeat: false,
                text: "s".to_owned(),
                alt: false,
                control: false,
                shift: false,
                meta: true,
            }
        ));
    } else {
        assert_eq!(recorded.as_deref(), Some("Meta+S"));
    }
}

#[test]
fn easing_options_match_the_qt_parameter_contracts() {
    assert_eq!(easing_label("ease_in_out_elastic"), "Elastic Ease in/out");
    assert_eq!(easing_label("ease_out_sine"), "Sine Ease out");
    assert_eq!(easing_label("ease_in_quad"), "Quadratic Ease in");
    assert_eq!(easing_label("ease_out_in_circ"), "Circular Ease out/in");
    assert_eq!(easing_label("ease_in_bounce"), "Bounce Ease in");
    assert_eq!(easing_name_at(0), "none");
    assert_eq!(easing_name_at(-1), "none");

    let random = easing_options("random", 0, 1.0, 0.3, &[0.33, 0.0, 0.66, 1.0, 1.0, 1.0]);
    assert_eq!(random["interp"], "random");
    assert_eq!(random["modeParams"]["stepFrames"], 1);

    let elastic = easing_options(
        "ease_out_elastic",
        1,
        f32::INFINITY,
        0.0,
        &[0.33, 0.0, 0.66, 1.0, 1.0, 1.0],
    );
    assert_eq!(elastic["modeParams"]["amplitude"], 1.0);
    let period = elastic["modeParams"]["period"]
        .as_f64()
        .expect("elastic period is numeric");
    assert!((period - 0.05).abs() < f64::from(f32::EPSILON));

    let custom = easing_options(
        "custom",
        1,
        1.0,
        0.3,
        &[-2.0, -1.0, 3.0, 2.0, 0.5, 0.5, 0.6, 0.6, 0.8, 0.8, 1.0, 1.0],
    );
    assert_eq!(
        custom["points"],
        json!([0.0, -1.0, 1.0, 2.0, 0.5, 0.5, 0.6, 0.6, 0.8, 0.8, 1.0, 1.0])
    );
    assert_eq!(
        easing_options("unknown", 1, 1.0, 0.3, &[0.0; 6])["interp"],
        "none"
    );

    let linear = easing_preview_path(&easing_options(
        "linear",
        1,
        1.0,
        0.3,
        BezierCurve::default().points(),
    ));
    assert!(linear.starts_with("M 0 1"));
    assert!(linear.contains(" L 0.5 0.5"));
    assert!(linear.ends_with(" L 1 0"));

    let mut curve = BezierCurve::default();
    assert!(curve.insert_anchor(0.5, 0.25));
    let tangents = easing_tangent_path(&curve);
    assert!(tangents.contains("M 0 1 L 0.165 0.9175"));
    assert!(tangents.contains("M 0.5 0.75 L 0.33 0.835"));
}

#[test]
fn easing_catalog_matches_the_qt_categories_and_filtering() {
    CURRENT_UI_LANGUAGE.with(|language| language.set(UiLanguage::English));
    let curve = BezierCurve::default();
    let rows = easing_catalog_rows("", 1, 1.0, 0.3, curve.points());
    assert_eq!(
        rows.iter()
            .filter(|row| row.header)
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>(),
        vec![
            "Basic",
            "Standard curves",
            "Strong curves",
            "Bounce and elasticity",
            "Special"
        ]
    );

    let mut actual_names = rows
        .iter()
        .filter(|row| !row.header)
        .map(|row| row.name.as_str().to_owned())
        .collect::<Vec<_>>();
    let mut expected_names = keyframe_interpolation_names()
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    actual_names.sort();
    expected_names.sort();
    assert_eq!(actual_names, expected_names);
    assert!(rows.iter().filter(|row| !row.header).all(|row| {
        easing_name_at(row.easing_index) == row.name.as_str()
            && row.preview_path.as_str().starts_with("M 0 1")
    }));

    let bounce = easing_catalog_rows("Bo_Un_Ce", 1, 1.0, 0.3, curve.points());
    assert_eq!(bounce.len(), 5);
    assert!(bounce[0].header);
    assert_eq!(bounce[0].label.as_str(), "Bounce and elasticity");
    assert!(
        bounce[1..]
            .iter()
            .all(|row| row.name.as_str().contains("bounce"))
    );
    CURRENT_UI_LANGUAGE.with(|language| language.set(UiLanguage::Japanese));
    let localized_bounce = easing_catalog_rows("跳ね返り", 1, 1.0, 0.3, curve.points());
    assert!(!localized_bounce.is_empty());
    assert!(
        localized_bounce
            .iter()
            .filter(|row| !row.header)
            .all(|row| row.name.as_str().contains("bounce"))
    );
    assert!(
        localized_bounce
            .iter()
            .any(|row| row.name.as_str() == "ease_in_bounce")
    );
    CURRENT_UI_LANGUAGE.with(|language| language.set(UiLanguage::English));
}

#[test]
fn easing_catalog_previews_follow_live_mode_parameters() {
    let curve = BezierCurve::default();
    let random_preview = |step_frames| {
        easing_catalog_rows("random", step_frames, 1.0, 0.3, curve.points())[1]
            .preview_path
            .to_string()
    };
    assert_ne!(random_preview(1), random_preview(4));

    let custom_default = easing_catalog_rows("custom", 1, 1.0, 0.3, curve.points())[1]
        .preview_path
        .to_string();
    let mut edited = curve.clone();
    assert!(edited.set_first_controls([0.1, 0.8, 0.9, 0.2]));
    let custom_edited = easing_catalog_rows("custom", 1, 1.0, 0.3, edited.points())[1]
        .preview_path
        .to_string();
    assert_ne!(custom_default, custom_edited);
}

#[test]
fn parameter_picker_helpers_preserve_qt_value_contracts() {
    assert_eq!(
        qt_file_filters("Video Files (*.mp4 *.mov);;Images (*.png *.jpg)"),
        vec![
            (
                "Video Files".to_owned(),
                vec!["mp4".to_owned(), "mov".to_owned()]
            ),
            (
                "Images".to_owned(),
                vec!["png".to_owned(), "jpg".to_owned()]
            )
        ]
    );
    assert!(qt_file_filters("").is_empty());
    assert_eq!(parse_qt_color("#abc"), [255, 0xaa, 0xbb, 0xcc]);
    assert_eq!(parse_qt_color("#80ff0000"), [0x80, 0xff, 0, 0]);
    assert_eq!(parse_qt_color("invalid"), [255; 4]);
    assert_eq!(format_qt_color(255, 0, 16, 255), "#ff0010");
    assert_eq!(format_qt_color(300, -1, 16, 128), "#80ff0010");
}

#[test]
fn font_picker_filter_is_case_insensitive_and_stable() {
    let families = vec![
        "Arial".to_owned(),
        "Noto Sans CJK JP".to_owned(),
        "Noto Serif".to_owned(),
    ];
    assert_eq!(
        filtered_font_families(&families, "  NOTO ")
            .into_iter()
            .map(|family| family.to_string())
            .collect::<Vec<_>>(),
        vec!["Noto Sans CJK JP", "Noto Serif"]
    );
    assert_eq!(filtered_font_families(&families, "").len(), 3);
}

#[test]
fn zoom_mapping_matches_the_qt_piecewise_scale() {
    assert_eq!(zoom_percent_to_scale(10.0), 0.1);
    assert_eq!(zoom_percent_to_scale(100.0), 1.0);
    assert_eq!(zoom_percent_to_scale(200.0), 4.0);
    assert_eq!(zoom_percent_to_scale(400.0), 10.0);
    assert!((scale_to_zoom_percent(4.0) - 200.0).abs() < f32::EPSILON);
}

fn timeline_scroll_input() -> TimelineScrollInput {
    TimelineScrollInput {
        delta_x: 20.0,
        delta_y: 120.0,
        content_x: 500.0,
        viewport_x: -300.0,
        viewport_y: -90.0,
        visible_width: 800.0,
        viewport_width: 3_600.0,
        visible_height: 300.0,
        viewport_height: 3_840.0,
        duration_frames: 3_600.0,
        alt: false,
        control: false,
        shift: false,
        ruler_zoom: false,
        pixels_per_frame: 1.0,
    }
}

#[test]
fn timeline_wheel_matches_qt_axis_and_modifier_routing() {
    let zoom = (10.0, 400.0, 10.0);
    let horizontal = plan_timeline_scroll_with(timeline_scroll_input(), zoom);
    assert_eq!(horizontal.viewport_x, -180.0);
    assert_eq!(horizontal.viewport_y, -90.0);

    let vertical = plan_timeline_scroll_with(
        TimelineScrollInput {
            shift: true,
            ..timeline_scroll_input()
        },
        zoom,
    );
    assert_eq!(vertical.viewport_x, -300.0);
    assert_eq!(vertical.viewport_y, 0.0);
}

#[test]
fn timeline_wheel_zoom_preserves_the_pointer_anchor() {
    let zoom = (10.0, 400.0, 10.0);
    let stepped = plan_timeline_scroll_with(
        TimelineScrollInput {
            control: true,
            ..timeline_scroll_input()
        },
        zoom,
    );
    assert!((stepped.pixels_per_frame - 1.3).abs() < f32::EPSILON);
    assert!((stepped.viewport_x + 450.0).abs() < f32::EPSILON);

    let ruler = plan_timeline_scroll_with(
        TimelineScrollInput {
            ruler_zoom: true,
            ..timeline_scroll_input()
        },
        zoom,
    );
    assert!((ruler.pixels_per_frame - 1.1).abs() < f32::EPSILON);
    assert!((ruler.viewport_x + 350.0).abs() < f32::EPSILON);
}

#[test]
fn object_setting_rows_keep_effect_control_and_option_order() {
    let settings = ObjectSettings {
        clip_id: 7,
        clip_label: "Rectangle".to_owned(),
        audio_plugin_mode: false,
        effects: vec![ObjectEffect {
            index: 1,
            id: "blur".to_owned(),
            name: "Blur".to_owned(),
            enabled: false,
            selected: true,
            removable: true,
            controls: vec![
                ObjectControl {
                    kind: ObjectControlKind::Header,
                    source_kind: "header".to_owned(),
                    param: None,
                    label: "Quality".to_owned(),
                    minimum: None,
                    maximum: None,
                    step: None,
                    decimals: None,
                    unit: String::new(),
                    filter: String::new(),
                    disabled: false,
                    keyframed: false,
                    expression: None,
                    script_readout: None,
                    value: serde_json::Value::Null,
                    relative_frame: 0,
                    clip_duration: 100,
                    interval_start: 0,
                    interval_end: 100,
                    start_value: serde_json::Value::Null,
                    end_value: serde_json::Value::Null,
                    start_interpolation: "constant".to_owned(),
                    keyframes: Vec::new(),
                    options: Vec::new(),
                },
                ObjectControl {
                    kind: ObjectControlKind::Choice,
                    source_kind: "enum".to_owned(),
                    param: Some("mode".to_owned()),
                    label: "Mode".to_owned(),
                    minimum: None,
                    maximum: None,
                    step: None,
                    decimals: None,
                    unit: String::new(),
                    filter: String::new(),
                    disabled: false,
                    keyframed: true,
                    expression: None,
                    script_readout: None,
                    value: json!("high"),
                    relative_frame: 10,
                    clip_duration: 100,
                    interval_start: 0,
                    interval_end: 100,
                    start_value: json!("high"),
                    end_value: json!("high"),
                    start_interpolation: "linear".to_owned(),
                    keyframes: Vec::new(),
                    options: vec![
                        ObjectControlOption {
                            value: json!("low"),
                            label: "Low".to_owned(),
                        },
                        ObjectControlOption {
                            value: json!("high"),
                            label: "High".to_owned(),
                        },
                    ],
                },
                ObjectControl {
                    kind: ObjectControlKind::Number,
                    source_kind: "slider".to_owned(),
                    param: Some("size".to_owned()),
                    label: "Size".to_owned(),
                    minimum: Some(0.0),
                    maximum: Some(100.0),
                    step: Some(1.0),
                    decimals: Some(1),
                    unit: "px".to_owned(),
                    filter: String::new(),
                    disabled: false,
                    keyframed: true,
                    expression: None,
                    script_readout: None,
                    value: json!(10.0),
                    relative_frame: 10,
                    clip_duration: 100,
                    interval_start: 0,
                    interval_end: 20,
                    start_value: json!(0.0),
                    end_value: json!(20.0),
                    start_interpolation: "linear".to_owned(),
                    keyframes: vec![
                        KeyframePoint {
                            frame: 0,
                            value: json!(0.0),
                            interpolation: "linear".to_owned(),
                            options: json!({"interp":"linear"}),
                        },
                        KeyframePoint {
                            frame: 20,
                            value: json!(20.0),
                            interpolation: "ease_in".to_owned(),
                            options: json!({"interp":"ease_in"}),
                        },
                    ],
                    options: Vec::new(),
                },
            ],
        }],
        audio_plugins: Vec::new(),
    };

    let rows = object_settings_rows(&settings);
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0].row_kind.as_str(), "effect");
    assert_eq!(rows[1].row_kind.as_str(), "header");
    assert_eq!(rows[2].row_kind.as_str(), "choice");
    assert_eq!(rows[2].selected_option, 1);
    assert!(rows[2].keyframed);
    assert_eq!(rows[2].option_labels.row_count(), 2);
    assert_eq!(rows[2].option_labels.row_data(0).as_deref(), Some("Low"));
    assert_eq!(rows[2].option_labels.row_data(1).as_deref(), Some("High"));
    assert_eq!(rows[3].row_kind.as_str(), "number");
    assert!(rows[3].range_mode);
    assert_eq!((rows[3].start_frame, rows[3].end_frame), (0, 20));
    assert_eq!(rows[3].text_value.as_str(), "0.0");
    assert_eq!(rows[3].end_text_value.as_str(), "20.0");
    assert_eq!(rows[4].row_kind.as_str(), "keyframes");
    assert_eq!(rows[4].keyframe_markers.row_count(), 3);
    assert!(!rows[4].keyframe_markers.row_data(0).unwrap().draggable);
    assert!(rows[4].keyframe_markers.row_data(1).unwrap().draggable);
    let virtual_end = rows[4].keyframe_markers.row_data(2).unwrap();
    assert_eq!(virtual_end.frame, 100);
    assert!(virtual_end.virtual_end);
}

#[test]
fn audio_plugin_rows_use_current_values_and_protect_qt_endpoints() {
    let control = ObjectControl {
        kind: ObjectControlKind::Number,
        source_kind: "slider".to_owned(),
        param: Some("0".to_owned()),
        label: "Gain".to_owned(),
        minimum: Some(0.0),
        maximum: Some(1.0),
        step: Some(0.01),
        decimals: Some(3),
        unit: "dB".to_owned(),
        filter: String::new(),
        disabled: false,
        keyframed: true,
        expression: None,
        script_readout: None,
        value: json!(0.5),
        relative_frame: 50,
        clip_duration: 100,
        interval_start: 20,
        interval_end: 80,
        start_value: json!(0.2),
        end_value: json!(0.8),
        start_interpolation: "linear".to_owned(),
        keyframes: vec![
            KeyframePoint {
                frame: 0,
                value: json!(0.0),
                interpolation: "linear".to_owned(),
                options: json!({"interp":"linear"}),
            },
            KeyframePoint {
                frame: 50,
                value: json!(0.5),
                interpolation: "linear".to_owned(),
                options: json!({"interp":"linear"}),
            },
            KeyframePoint {
                frame: 100,
                value: json!(1.0),
                interpolation: "linear".to_owned(),
                options: json!({"interp":"linear"}),
            },
        ],
        options: Vec::new(),
    };
    let rows = object_settings_rows(&ObjectSettings {
        clip_id: 9,
        clip_label: "Audio".to_owned(),
        audio_plugin_mode: true,
        effects: Vec::new(),
        audio_plugins: vec![AudioPluginSettings {
            index: 0,
            id: "gain".to_owned(),
            name: "Gain".to_owned(),
            format: "CLAP".to_owned(),
            enabled: true,
            selected: true,
            controls: vec![control],
        }],
    });

    assert_eq!(rows.len(), 3);
    assert!(rows[0].audio_plugin);
    assert!(!rows[0].header_toggle_visible);
    assert_eq!(rows[1].start_frame, 50);
    assert_eq!(rows[1].text_value.as_str(), "0.500");
    assert!(!rows[1].range_mode);
    assert!(rows[1].interactive);
    let markers = &rows[2].keyframe_markers;
    assert_eq!(markers.row_count(), 3);
    assert!(!markers.row_data(0).unwrap().removable);
    assert!(markers.row_data(1).unwrap().removable);
    assert!(!markers.row_data(1).unwrap().draggable);
    assert!(!markers.row_data(2).unwrap().removable);
}

/// A keyframed numeric control, the shape a live drag refreshes.
fn keyframed_number_control(param: &str, label: &str, value: f64, frames: &[i32]) -> ObjectControl {
    ObjectControl {
        kind: ObjectControlKind::Number,
        source_kind: "slider".to_owned(),
        param: Some(param.to_owned()),
        label: label.to_owned(),
        minimum: Some(0.0),
        maximum: Some(100.0),
        step: Some(1.0),
        decimals: Some(1),
        unit: String::new(),
        filter: String::new(),
        disabled: false,
        keyframed: true,
        expression: None,
        script_readout: None,
        value: json!(value),
        relative_frame: 0,
        clip_duration: 100,
        interval_start: 0,
        interval_end: 100,
        start_value: json!(value),
        end_value: json!(value),
        start_interpolation: "linear".to_owned(),
        keyframes: frames
            .iter()
            .map(|frame| KeyframePoint {
                frame: *frame,
                value: json!(value),
                interpolation: "linear".to_owned(),
                options: json!({"interp": "linear"}),
            })
            .collect(),
        options: Vec::new(),
    }
}

/// Two effects, the second of them keyframed, which is what the row-preview tests edit.
fn keyframed_settings(amount: f64, amount_frames: &[i32]) -> ObjectSettings {
    ObjectSettings {
        clip_id: 3,
        clip_label: "Clip".to_owned(),
        audio_plugin_mode: false,
        effects: vec![
            ObjectEffect {
                index: 0,
                id: "blur".to_owned(),
                name: "Blur".to_owned(),
                enabled: true,
                selected: false,
                removable: true,
                controls: vec![keyframed_number_control("size", "Size", 10.0, &[0])],
            },
            ObjectEffect {
                index: 1,
                id: "color".to_owned(),
                name: "Color".to_owned(),
                enabled: true,
                selected: true,
                removable: true,
                controls: vec![keyframed_number_control(
                    "amount",
                    "Amount",
                    amount,
                    amount_frames,
                )],
            },
        ],
        audio_plugins: Vec::new(),
    }
}

#[test]
fn script_rows_keep_expression_readouts_separate_from_keyframe_inputs() {
    let mut settings = keyframed_settings(12.0, &[0, 100]);
    let effect = &mut settings.effects[1];
    effect.name = "Script".into();
    effect.id = "aviutl_script".into();
    let control = &mut effect.controls[0];
    control.source_kind = "script".into();
    control.param = Some("track0".into());
    control.expression = Some("value * 2".into());
    control.script_readout = Some(24.0);
    control.end_value = json!(18.0);
    let rows = object_settings_rows(&settings);
    let row = rows
        .iter()
        .find(|row| row.param_name == "track0" && row.row_kind == "number")
        .unwrap();
    assert!(row.has_expression);
    assert!(row.label.starts_with("ƒ 24.0"));
    assert_eq!((row.number_value, row.end_number_value), (12.0, 18.0));

    settings.effects[1].controls[0].script_readout = None;
    let rows = object_settings_rows(&settings);
    let row = rows
        .iter()
        .find(|row| row.param_name == "track0" && row.row_kind == "number")
        .unwrap();
    assert!(
        row.has_expression,
        "the stored binding can still be cleared"
    );
    assert!(!row.label.contains('ƒ'));
    assert_eq!((row.number_value, row.end_number_value), (12.0, 18.0));
}

#[test]
fn mixed_object_settings_hide_primary_only_script_readouts() {
    use crate::object_settings::{object_settings_sync_key, sync_object_settings};
    use slint::{ModelRc, VecModel};
    i_slint_backend_testing::init_no_event_loop();
    let window = crate::ObjectSettingsWindow::new().unwrap();
    window.set_effects(ModelRc::new(VecModel::default()));
    window.set_setting_rows(ModelRc::new(VecModel::default()));
    let clip = |id, value| {
        json!({
            "id":id,"sceneId":1,"type":"aviutl_script","layer":0,"start":(id-1)*30,"duration":30,
            "effects":[{"id":"aviutl_script","params":{"track0":value},"expressions":{"track0":"value * 2"}}]
        })
    };
    let input = serde_json::to_vec(&json!({
        "version":3,"scenes":[{"id":1,"duration":120}],"clips":[clip(1,12),clip(2,18)]
    }))
    .unwrap();
    let mut model = ApplicationModel::default();
    model.add_project_session(ProjectSession::from_json(&input).unwrap());
    let catalog = EffectCatalog::load().0;
    let track = |model: &ApplicationModel| {
        sync_object_settings(&window, model, &catalog);
        window
            .get_setting_rows()
            .iter()
            .find(|row| row.param_name == "track0" && row.row_kind == "number")
            .unwrap()
    };
    model.current_workspace_mut().unwrap().click_clip(1, false);
    let single = object_settings_sync_key(&model);
    assert!(track(&model).label.starts_with("ƒ 24.0"));
    // Keep the primary clip, document revision and playhead unchanged.
    model
        .current_workspace_mut()
        .unwrap()
        .select_layer_contents(0);
    assert_ne!(object_settings_sync_key(&model), single);
    let row = track(&model);
    assert!(row.mixed && row.has_expression);
    assert!(!row.label.contains('ƒ'));
    assert_eq!(row.number_value, 12.0);
    model.current_workspace_mut().unwrap().click_clip(1, false);
    assert!(track(&model).label.starts_with("ƒ 24.0"));
}

#[test]
fn parameter_preview_rewrites_only_the_edited_parameter_rows() {
    // A live drag refreshes the projected rows in place instead of rebuilding
    // the list. Every numeric control projects a "number" row plus a
    // "keyframes" row, so matching a row by kind alone would repaint the first
    // numeric parameter of the stack with another effect's label, value,
    // range, and markers.
    // Drag the second effect's "amount" from 0.4 to 0.8 and move its second
    // keyframe; the first effect's "size" keeps its single keyframe.
    let current_rows = object_settings_rows(&keyframed_settings(0.4, &[0, 40]));
    let updated_rows = object_settings_rows(&keyframed_settings(0.8, &[0, 60]));
    let updates = parameter_row_updates(&current_rows, &updated_rows, false, 1, "amount");

    assert_eq!(updates.len(), 2, "the number row and its keyframes row");
    for (index, refreshed) in &updates {
        let current = &current_rows[*index];
        assert_eq!(current.param_name.as_str(), "amount");
        assert_eq!(refreshed.row_kind, current.row_kind);
        let expected = updated_rows
            .iter()
            .find(|row| is_same_parameter_row(current, row))
            .expect("the refreshed projection keeps the parameter");
        assert_eq!(refreshed.label, expected.label);
        if refreshed.row_kind == "number" {
            // The keyframes row carries no label of its own.
            assert_eq!(refreshed.label.as_str(), "Amount");
        }
        assert_ne!(
            refreshed.text_value, current.text_value,
            "the edited value reaches the live row"
        );
        assert_eq!(refreshed.text_value, expected.text_value);
        assert_eq!(refreshed.number_value, expected.number_value);
        assert_eq!(refreshed.minimum, expected.minimum);
        assert_eq!(refreshed.maximum, expected.maximum);
        assert_eq!(
            refreshed.keyframe_markers.row_count(),
            expected.keyframe_markers.row_count()
        );
    }
    // The keyframes row carries the dragged parameter's own markers: the
    // second keyframe moved from frame 40 to 60, next to the clip end marker.
    let (marker_index, refreshed_keyframes) = updates
        .iter()
        .find(|(index, _)| current_rows[*index].row_kind == "keyframes")
        .expect("the dragged parameter has a keyframes row");
    let marker_frames = |markers: &slint::ModelRc<crate::KeyframeMarkerData>| {
        (0..markers.row_count())
            .filter_map(|index| markers.row_data(index))
            .map(|marker| marker.frame)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        marker_frames(&current_rows[*marker_index].keyframe_markers),
        vec![0, 40, 100]
    );
    assert_eq!(
        marker_frames(&refreshed_keyframes.keyframe_markers),
        vec![0, 60, 100]
    );

    // The other effect's number row still carries its own label, and the
    // kind-only rule this replaced would have rewritten exactly that row.
    let (size_number_index, size_number) = current_rows
        .iter()
        .enumerate()
        .find(|(_, row)| row.param_name == "size" && row.row_kind == "number")
        .expect("the first effect's numeric parameter is projected");
    assert_eq!(size_number.label.as_str(), "Size");
    assert_eq!(marker_frames(&size_number.keyframe_markers), vec![0, 100]);
    assert!(
        updates.iter().all(|(index, _)| *index != size_number_index),
        "the other effect's rows are never rewritten"
    );
}

#[test]
fn a_live_preview_keeps_the_start_field_read_only() {
    // The projection makes the interval-start field read-only when several objects are selected,
    // because the setter behind it edits the primary clip's keyframe track. A drag refreshes the row
    // through `parameter_row_updates`; re-enabling the field there would hand the user a control that
    // silently edits one object while the rest of the row edits the selection.
    let mut current_rows = object_settings_rows(&keyframed_settings(0.4, &[0, 40]));
    let number_index = current_rows
        .iter()
        .position(|row| row.param_name == "amount" && row.row_kind == "number")
        .expect("the dragged parameter has a number row");
    current_rows[number_index].start_interactive = false;

    let updated_rows = object_settings_rows(&keyframed_settings(0.8, &[0, 60]));
    let updates = parameter_row_updates(&current_rows, &updated_rows, false, 1, "amount");
    let (_, refreshed) = updates
        .iter()
        .find(|(index, _)| *index == number_index)
        .expect("the dragged row is refreshed");
    assert!(
        !refreshed.start_interactive,
        "a preview must not re-enable a start field the projection disabled"
    );
}

#[test]
fn context_search_arrow_keys_clamp_and_enter_from_both_ends() {
    use crate::object_settings::moved_context_search_selection as moved;
    // Nothing highlighted: Down enters at the first result, Up at the last.
    assert_eq!(moved(-1, 3, 1), 0);
    assert_eq!(moved(-1, 3, -1), 2);
    // Movement clamps at both ends instead of wrapping past the list.
    assert_eq!(moved(2, 3, 1), 2);
    assert_eq!(moved(0, 3, -1), 0);
    // Ordinary steps move by one.
    assert_eq!(moved(0, 3, 1), 1);
    assert_eq!(moved(2, 3, -1), 1);
    // A single result is reachable and stayable from either direction.
    assert_eq!(moved(-1, 1, 1), 0);
    assert_eq!(moved(-1, 1, -1), 0);
    // An empty result set clears the highlight.
    assert_eq!(moved(-1, 0, 1), -1);
    assert_eq!(moved(4, 0, -1), -1);
}

#[test]
fn speed_multiplier_matches_the_qt_spinbox_text() {
    // Qt shows the transport speed as a multiplier with one decimal
    // (MainWindow.qml:1143-1145). Slint's SpinBox edits the percent value, so the
    // multiplier is projected beside it and must agree.
    assert_eq!(speed_multiplier_text(100), "1.0x");
    assert_eq!(speed_multiplier_text(10), "0.1x");
    assert_eq!(speed_multiplier_text(400), "4.0x");
    assert_eq!(speed_multiplier_text(150), "1.5x");
}

#[test]
fn frame_counter_zero_pads_like_qt() {
    // Qt pads the current frame to the total's digit count
    // (MainWindow.qml:1041) so the transport label keeps a stable width.
    assert_eq!(frame_counter_text(0, 3600), "0000 / 3600");
    assert_eq!(frame_counter_text(42, 3600), "0042 / 3600");
    assert_eq!(frame_counter_text(3600, 3600), "3600 / 3600");
    assert_eq!(frame_counter_text(7, 90), "07 / 90");
    assert_eq!(frame_counter_text(5, 0), "5 / 0");
    // A playhead past the duration never renders a negative number.
    assert_eq!(frame_counter_text(-3, 100), "000 / 100");
}

#[test]
fn a_hand_edited_settings_file_cannot_produce_an_unusable_project() {
    use freya_nle_app::settings::SettingsStore;

    // Every value here is a spelling the parser accepts but the application
    // cannot act on: a float that parses as NaN, integers past `i32`, and a
    // scale that would divide by zero. `1e400` is not in the list because
    // serde_json rejects it as a number and the whole file then fails to load
    // (covered by the read-side test); `"1e400"` is the string version that
    // *does* load and parse.
    let hostile = serde_json::json!({
        "defaultProjectWidth": 1e300,
        "defaultProjectHeight": -1e300,
        "defaultProjectFps": "NaN",
        "defaultProjectSampleRate": -3_000_000_000i64,
        "defaultProjectFrames": "inf",
        "defaultClipDuration": -1,
        "previewRenderScale": "NaN",
        "timelineZoomMin": 1e300,
        "timelineZoomMax": -1e300,
        "timelineZoomStep": "inf",
        "exportDefaultAudioBitrateKbps": -3_000_000_000i64,
        "exportDefaultBitrateMbps": "NaN",
        "undoCount": "not-a-number"
    });
    let path = std::env::temp_dir().join(format!(
        "freya-nle-hostile-settings-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::write(
        &path,
        serde_json::to_vec(&hostile).expect("hostile document serializes"),
    )
    .expect("fixture writes");
    let (store, status) = SettingsStore::load_from(path.clone(), serde_json::Map::new());
    assert!(status.contains("loaded"), "the file still loads: {status}");

    // The values reach a consumer clamped into something a project can be
    // created from, rather than NaN or a saturated extreme.
    let defaults = crate::settings::project_defaults(&store);
    assert!((1..=16_000).contains(&defaults.width), "{defaults:?}");
    assert!((1..=16_000).contains(&defaults.height), "{defaults:?}");
    assert!(
        defaults.fps.is_finite() && (1.0..=240.0).contains(&defaults.fps),
        "{defaults:?}"
    );
    assert!(
        (8_000..=192_000).contains(&defaults.sample_rate),
        "{defaults:?}"
    );
    assert!((1..=1_000_000).contains(&defaults.duration), "{defaults:?}");

    // Zoom settings are a tuple the timeline presses into service; a NaN pair
    // would make every scroll accumulate NaN.
    let (minimum, maximum, step) = crate::shortcuts::timeline_zoom_settings(&store);
    for value in [minimum, maximum, step] {
        assert!(value.is_finite(), "zoom setting {value} is not finite");
        assert!(value >= 1.0, "zoom setting {value} is below 1");
    }
    assert!(minimum <= maximum, "{minimum} > {maximum}");

    // Preview scale is clamped by the caller, which only works on a finite
    // input. This is the read the render surface used to receive unclamped.
    let scale = store.f64_value("previewRenderScale", 1.0);
    assert!(scale.is_finite(), "preview scale {scale} is not finite");

    let _ = std::fs::remove_file(path);
}

#[test]
fn creation_defaults_round_trip_through_settings() {
    use freya_nle_app::settings::SettingsStore;

    let path = std::env::temp_dir().join(format!(
        "freya-nle-defaults-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let (mut store, _) = SettingsStore::load_from(path.clone(), serde_json::Map::new());
    let mut params = serde_json::Map::new();
    params.insert("fontSize".to_owned(), json!(72));
    crate::settings::save_effect_default(&mut store, "text", &params).expect("default saves");
    let defaults = crate::settings::effect_defaults(&store);
    assert_eq!(defaults["text"]["fontSize"], json!(72));

    crate::settings::clear_effect_default(&mut store, "text").expect("default clears");
    assert!(crate::settings::effect_defaults(&store).is_empty());
    assert!(store.value("effectDefaults").is_none());
    let _ = std::fs::remove_file(path);
}

#[test]
fn text_presets_round_trip_and_feed_the_parser() {
    use freya_nle_app::settings::SettingsStore;
    use serde_json::json;

    let path = std::env::temp_dir().join(format!(
        "freya-nle-text-presets-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let (mut store, _) = SettingsStore::load_from(path.clone(), serde_json::Map::new());
    let mut params = serde_json::Map::new();
    params.insert("fontFamily".to_owned(), json!("Georgia"));
    params.insert("fontSize".to_owned(), json!(96));
    params.insert("color".to_owned(), json!("#112233"));
    params.insert("fontBold".to_owned(), json!(true));

    crate::settings::save_text_preset(&mut store, "Title", &params).expect("preset saves");
    assert_eq!(crate::settings::text_preset_names(&store), vec!["Title"]);
    // A name that could never be addressed by `<$name>` is rejected.
    assert!(crate::settings::save_text_preset(&mut store, "bad>name", &params).is_err());
    assert!(
        crate::settings::save_text_preset(&mut store, "empty", &serde_json::Map::new()).is_err()
    );

    crate::settings::sync_text_presets(&store);
    let runs = freya_nle_core::api::parse_text_runs_at(
        "a<$Title>b",
        freya_nle_core::api::TextBaseStyle {
            color: freya_nle_core::api::RgbaColor {
                red: 0xff,
                green: 0xff,
                blue: 0xff,
                alpha: 0xff,
            },
            outline_color: freya_nle_core::api::RgbaColor {
                red: 0,
                green: 0,
                blue: 0,
                alpha: 0xff,
            },
            font_size: 48.0,
            letter_spacing: 0.0,
            font_family: None,
            outline_width: None,
            bold: false,
            italic: false,
            line_spacing: None,
            anchor: freya_nle_core::api::TextAnchor::Flow,
            x_scale: 1.0,
            y_scale: 1.0,
            rotation: 0.0,
            ruby: None,
            emoji: None,
        },
        0.0,
        0.0,
    );
    let preset_run = runs.last().expect("preset run");
    assert_eq!(preset_run.text, "b");
    assert_eq!(preset_run.font_size, 96.0);
    assert_eq!(preset_run.font_family.as_deref(), Some("Georgia"));
    assert!(preset_run.bold);
    assert_eq!(
        (
            preset_run.color.red,
            preset_run.color.green,
            preset_run.color.blue
        ),
        (0x11, 0x22, 0x33)
    );

    crate::settings::delete_text_preset(&mut store, "Title").expect("preset deletes");
    assert!(crate::settings::text_preset_names(&store).is_empty());
    assert!(store.value("textPresets").is_none());
    freya_nle_core::api::set_text_presets(Vec::new());
    let _ = std::fs::remove_file(path);
}

#[test]
fn palette_colours_round_trip_and_reach_the_parser() {
    use freya_nle_app::settings::SettingsStore;

    let path = std::env::temp_dir().join(format!(
        "freya-nle-palette-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let (mut store, _) = SettingsStore::load_from(path.clone(), serde_json::Map::new());
    crate::settings::save_palette_color(&mut store, "accent", "#112233").expect("saves");
    assert_eq!(
        crate::settings::text_palette(&store),
        vec![crate::settings::PaletteEntry {
            name: "accent".to_owned(),
            color: "#112233".to_owned(),
        }]
    );
    // Names that could never be addressed, and colours that are not #rrggbb,
    // are refused rather than stored.
    assert!(crate::settings::save_palette_color(&mut store, "a>b", "#112233").is_err());
    assert!(crate::settings::save_palette_color(&mut store, "a,b", "#112233").is_err());
    assert!(crate::settings::save_palette_color(&mut store, "accent", "#11223").is_err());
    assert!(crate::settings::save_palette_color(&mut store, "accent", "11223g").is_err());
    // The hash is optional and the stored form always has it: the dialog shows
    // the "#" beside the field instead of asking the user to type it.
    crate::settings::save_palette_color(&mut store, "plain", "AABBCC").expect("normalizes");
    assert_eq!(
        crate::settings::text_palette(&store)
            .into_iter()
            .find(|entry| entry.name == "plain")
            .expect("the entry is stored")
            .color,
        "#aabbcc"
    );

    crate::settings::sync_text_palette(&store);
    let runs = freya_nle_core::api::parse_text_runs_at(
        "<#accent>x",
        freya_nle_core::api::TextBaseStyle {
            color: freya_nle_core::api::RgbaColor {
                red: 0xff,
                green: 0xff,
                blue: 0xff,
                alpha: 0xff,
            },
            outline_color: freya_nle_core::api::RgbaColor {
                red: 0,
                green: 0,
                blue: 0,
                alpha: 0xff,
            },
            font_size: 48.0,
            letter_spacing: 0.0,
            font_family: None,
            outline_width: None,
            bold: false,
            italic: false,
            line_spacing: None,
            anchor: freya_nle_core::api::TextAnchor::Flow,
            x_scale: 1.0,
            y_scale: 1.0,
            rotation: 0.0,
            ruby: None,
            emoji: None,
        },
        0.0,
        0.0,
    );
    assert_eq!(
        (runs[0].color.red, runs[0].color.green, runs[0].color.blue),
        (0x11, 0x22, 0x33)
    );

    crate::settings::delete_palette_color(&mut store, "accent").expect("deletes");
    crate::settings::delete_palette_color(&mut store, "plain").expect("deletes");
    assert!(crate::settings::text_palette(&store).is_empty());
    // The flat single-palette key is replaced by the list shape on first write.
    assert!(store.value("textPalette").is_none());
    assert!(store.value("textPalettes").is_some());
    freya_nle_core::api::set_text_palette(Vec::new());
    let _ = std::fs::remove_file(path);
}

/// AviUtl2 keeps several switchable palettes (パレットを切替) and lets the user
/// create, rename and delete them, refusing a duplicate name with
/// 同名のパレットが存在しています. One fixed palette was a visible gap.
#[test]
fn several_palettes_can_be_created_switched_renamed_and_deleted() {
    use freya_nle_app::settings::SettingsStore;

    let path = std::env::temp_dir().join(format!(
        "freya-nle-palettes-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let (mut store, _) = SettingsStore::load_from(path.clone(), serde_json::Map::new());

    // Nothing stored yet: one palette so the dialog always has something to show.
    assert_eq!(
        crate::settings::named_palettes(&store)
            .iter()
            .map(|palette| palette.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Default"]
    );
    assert_eq!(crate::settings::active_palette_name(&store), "Default");

    // A second palette starts empty and becomes the active one.
    assert_eq!(
        crate::settings::create_palette(&mut store, "Print").expect("creates"),
        "Print"
    );
    assert_eq!(crate::settings::active_palette_name(&store), "Print");
    assert!(crate::settings::text_palette(&store).is_empty());

    // A duplicate name is refused rather than shadowing the existing palette.
    let duplicate = crate::settings::create_palette(&mut store, "Print").expect_err("duplicate");
    assert!(duplicate.contains("already exists"), "{duplicate}");
    let blank = crate::settings::create_palette(&mut store, "   ").expect_err("blank");
    assert!(blank.contains("cannot be empty"), "{blank}");

    // Colours land in the active palette only.
    crate::settings::save_palette_color(&mut store, "ink", "#112233").expect("saves to Print");
    assert_eq!(crate::settings::text_palette(&store).len(), 1);

    // Switching back shows the other palette's colours, which are separate.
    crate::settings::set_active_palette(&mut store, "Default").expect("switches");
    assert_eq!(crate::settings::active_palette_name(&store), "Default");
    assert!(crate::settings::text_palette(&store).is_empty());
    crate::settings::save_palette_color(&mut store, "paper", "#ffffff").expect("saves to Default");
    assert_eq!(
        crate::settings::text_palette(&store)
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["paper"]
    );

    // Unknown names are refused instead of silently creating one.
    assert!(crate::settings::set_active_palette(&mut store, "Nope").is_err());

    // Renaming keeps the colours and drags the active selection along.
    crate::settings::set_active_palette(&mut store, "Print").expect("switch to Print");
    crate::settings::rename_palette(&mut store, "Print", "Ink").expect("renames");
    assert_eq!(crate::settings::active_palette_name(&store), "Ink");
    assert_eq!(
        crate::settings::text_palette(&store)
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["ink"]
    );
    let clash = crate::settings::rename_palette(&mut store, "Ink", "Default").expect_err("clash");
    assert!(clash.contains("already exists"), "{clash}");

    // Deleting falls back to a palette that still exists.
    crate::settings::delete_palette(&mut store, "Ink").expect("deletes");
    assert_eq!(crate::settings::active_palette_name(&store), "Default");
    assert_eq!(crate::settings::named_palettes(&store).len(), 1);

    // The last palette cannot be deleted: the dialog and `<#name>` need one.
    let last = crate::settings::delete_palette(&mut store, "Default").expect_err("last");
    assert!(last.contains("last palette"), "{last}");

    // Everything survives a reload, so the list shape is really persisted.
    let (reloaded, _) = SettingsStore::load_from(path.clone(), serde_json::Map::new());
    assert_eq!(
        crate::settings::named_palettes(&reloaded)
            .iter()
            .map(|palette| palette.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Default"]
    );
    assert_eq!(crate::settings::active_palette_name(&reloaded), "Default");

    freya_nle_core::api::set_text_palette(Vec::new());
    let _ = std::fs::remove_file(path);
}

/// A settings file written before multiple palettes existed has one flat
/// `textPalette` object. It has to read back as a usable palette, not vanish.
#[test]
fn a_single_palette_settings_file_upgrades_without_losing_colours() {
    use freya_nle_app::settings::SettingsStore;

    let path = std::env::temp_dir().join(format!(
        "freya-nle-palette-legacy-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::write(
        &path,
        br##"{"textPalette":{"accent":"#112233","muted":"#445566"}}"##,
    )
    .expect("fixture writes");
    let (mut store, _) = SettingsStore::load_from(path.clone(), serde_json::Map::new());

    // The old shape is read as the Default palette, with its colours intact.
    assert_eq!(crate::settings::active_palette_name(&store), "Default");
    assert_eq!(
        crate::settings::text_palette(&store)
            .iter()
            .map(|entry| (entry.name.as_str(), entry.color.as_str()))
            .collect::<Vec<_>>(),
        vec![("accent", "#112233"), ("muted", "#445566")]
    );

    // Adding a second palette rewrites the file and drops the old key, so the
    // upgrade happens once and does not leave two sources of truth.
    crate::settings::create_palette(&mut store, "Print").expect("creates");
    assert!(store.value("textPalette").is_none());
    assert!(store.value("textPalettes").is_some());
    let (reloaded, _) = SettingsStore::load_from(path.clone(), serde_json::Map::new());
    assert_eq!(
        crate::settings::named_palettes(&reloaded)
            .iter()
            .map(|palette| palette.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Default", "Print"]
    );
    assert_eq!(
        crate::settings::named_palettes(&reloaded)[0].entries.len(),
        2,
        "the legacy colours survived the rewrite"
    );

    freya_nle_core::api::set_text_palette(Vec::new());
    let _ = std::fs::remove_file(path);
}

#[test]
fn object_defaults_round_trip_and_are_scoped_by_object_type() {
    use freya_nle_app::settings::SettingsStore;
    use serde_json::json;

    let path = std::env::temp_dir().join(format!(
        "freya-nle-object-defaults-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let (mut store, _) = SettingsStore::load_from(path.clone(), serde_json::Map::new());
    let mut effects = serde_json::Map::new();
    let mut transform = serde_json::Map::new();
    transform.insert("x".to_owned(), json!(320));
    transform.insert("zoom".to_owned(), json!(150));
    effects.insert("transform".to_owned(), json!(transform));
    let mut text = serde_json::Map::new();
    text.insert("fontSize".to_owned(), json!(96));
    effects.insert("text".to_owned(), json!(text));

    crate::settings::save_object_default(&mut store, "text", &effects).expect("object default");
    // A later save replaces one effect's parameters and keeps the others.
    let mut later = serde_json::Map::new();
    later.insert("text".to_owned(), json!({"color": "#123456"}));
    crate::settings::save_object_default(&mut store, "text", &later).expect("merged");

    let saved = crate::settings::object_defaults_for(&store, "text");
    assert_eq!(saved["transform"]["zoom"], json!(150));
    assert_eq!(saved["text"]["color"], json!("#123456"));
    assert!(
        saved["text"].get("fontSize").is_none(),
        "an effect's parameters are replaced as a set"
    );
    // Another object type is unaffected.
    assert!(crate::settings::object_defaults_for(&store, "image").is_empty());
    assert!(crate::settings::save_object_default(&mut store, "", &effects).is_err());

    crate::settings::clear_object_default(&mut store, "text").expect("cleared");
    assert!(crate::settings::object_defaults(&store).is_empty());
    assert!(store.value("objectDefaults").is_none());
    let _ = std::fs::remove_file(path);
}

#[test]
fn mark_timecodes_and_labels_follow_the_ruler_reading() {
    assert_eq!(mark_timecode(0, 60), "00:00:00.00");
    assert_eq!(mark_timecode(72, 60), "00:00:01.12");
    // 3661 frames at 30 fps is 2 minutes 2 seconds and one frame.
    assert_eq!(mark_timecode(3661, 30), "00:02:02.01");
    // Negative frames and a zero rate clamp instead of producing nonsense.
    assert_eq!(mark_timecode(-5, 0), "00:00:00.00");

    assert_eq!(mark_label(30, 30, "  "), "00:00:01.00");
    assert_eq!(mark_label(30, 30, "intro"), "00:00:01.00 · intro");
    let long = "x".repeat(60);
    let label = mark_label(0, 60, &long);
    assert!(label.ends_with('…'), "a long note is clipped: {label}");
    assert_eq!(
        label.chars().filter(|character| *character == 'x').count(),
        40
    );
}

#[test]
fn scene_frame_rate_rounds_for_the_timecode() {
    // The ruler and footer count whole frames per second, so a fractional
    // project rate is rounded like a broadcast timecode.
    assert_eq!(scene_frame_rate(30.0), 30);
    assert_eq!(scene_frame_rate(29.97), 30);
    assert_eq!(scene_frame_rate(23.976), 24);
    assert_eq!(scene_frame_rate(59.94), 60);
    // A malformed rate must not divide by zero or print a negative rate.
    assert_eq!(scene_frame_rate(0.0), 60);
    assert_eq!(scene_frame_rate(-5.0), 60);
    assert_eq!(scene_frame_rate(f64::NAN), 60);
    assert_eq!(scene_frame_rate(0.4), 1);
    assert_eq!(scene_frame_rate(50_000.0), 1000);
}

#[test]
fn clip_colours_follow_the_aviutl2_object_groups() {
    // AviUtl2 colours audio and control objects; media objects stay on the
    // theme's video blue, which is why they have no explicit colour.
    let (audio, audio_dark_text) = timeline_clip_style("audio").expect("audio colour");
    assert_eq!(audio, slint::Color::from_rgb_u8(0xd0, 0x40, 0x30));
    assert!(!audio_dark_text, "audio clips keep white text");
    for control in ["camera", "camera_control", "scene"] {
        let (colour, dark_text) = timeline_clip_style(control).expect("control colour");
        assert_eq!(
            colour,
            slint::Color::from_rgb_u8(0x30, 0xb0, 0xc0),
            "{control}"
        );
        // Cyan is light enough that white text fails contrast.
        assert!(dark_text, "{control} should use dark text");
    }
    let (shape, shape_dark_text) = timeline_clip_style("star").expect("shape colour");
    assert_eq!(shape, slint::Color::from_rgb_u8(0x3b, 0x82, 0xf6));
    assert!(!shape_dark_text, "the shape blue keeps white text");
    assert!(timeline_clip_style("video").is_none());
    assert!(timeline_clip_style("text").is_none());
    assert!(timeline_clip_style("image").is_none());
}

#[test]
fn scene_resolution_text_matches_the_footer_format() {
    assert_eq!(scene_resolution_text(1920, 1080), "1920x1080");
    assert_eq!(scene_resolution_text(3840, 2160), "3840x2160");
    assert_eq!(scene_resolution_text(1, 1), "1x1");
}

#[test]
fn layer_header_click_toggles_visibility_and_selects_like_qt() {
    // Qt's LayerHeader.qml:95 sets visibility and selectedLayer on one left click.
    // The Slint port exposes these as two separate callbacks so an accessibility
    // activation can select without mutating visibility.
    let mut model = ApplicationModel::default();
    model.add_project_session(
        ProjectSession::from_json(
            br#"{"version":3,"settings":{"width":640,"height":360,"fps":60,"sampleRate":48000},
                "scenes":[{"id":1,"name":"Root","duration":100}],
                "clips":[{"id":1,"sceneId":1,"type":"video","start":0,"duration":50,"layer":0}]}"#,
        )
        .expect("validation project parses"),
    );
    let Some(workspace) = model.current_workspace_mut() else {
        panic!("project tab exists");
    };
    assert!(
        !workspace
            .selected_scene_document()
            .expect("scene exists")
            .hidden_layers
            .contains(&0),
        "layer zero starts visible"
    );

    // One header click hides the layer; a second restores it.
    assert!(workspace.toggle_layer_visibility(0));
    assert!(
        workspace
            .selected_scene_document()
            .expect("scene exists")
            .hidden_layers
            .contains(&0),
        "first click hides the layer"
    );
    assert!(workspace.toggle_layer_visibility(0));
    assert!(
        !workspace
            .selected_scene_document()
            .expect("scene exists")
            .hidden_layers
            .contains(&0),
        "second click shows the layer again"
    );

    // Selection is independent so an accessibility activation can select only.
    workspace.select_layer(3);
    assert_eq!(workspace.selected_layer(), 3);
    assert!(
        workspace
            .selected_scene_document()
            .expect("scene exists")
            .hidden_layers
            .is_empty(),
        "selecting never mutates visibility"
    );
}

#[test]
fn validation_fixture_matches_the_shape_of_a_saved_project() {
    // `--validate-gpu` / `--frames` load this fixture instead of a real file. A
    // clip without effects opens an empty object-settings panel, so keep the
    // fixture carrying what the app itself writes: `transform` plus the object
    // effect, for every clip.
    let session = crate::gpu::VALIDATION_PROJECT;
    let project = ProjectSession::from_json(session.as_bytes()).expect("fixture parses");
    let document = &project.document;
    let (catalog, _) = EffectCatalog::load();

    for clip in &document.clips {
        let effect_ids = clip
            .effects
            .iter()
            .map(|effect| effect.id.as_str())
            .collect::<Vec<_>>();
        assert!(
            effect_ids.contains(&clip.clip_type.as_str()),
            "clip {} ({}) must carry its object effect, got {effect_ids:?}",
            clip.id,
            clip.clip_type
        );
        if clip.clip_type != "audio" {
            assert!(
                effect_ids.contains(&"transform"),
                "clip {} ({}) must carry the standard drawing effect, got {effect_ids:?}",
                clip.id,
                clip.clip_type
            );
        }
        let projection = freya_nle_app::object_settings::project_object_settings(
            document,
            clip,
            clip.scene_id,
            clip.start,
            &catalog,
            |index| index == clip.effects.len() - 1,
        );
        assert!(
            projection
                .effects
                .iter()
                .filter(|effect| effect.id == clip.clip_type)
                .any(|effect| !effect.controls.is_empty()),
            "clip {} ({}) must expose the object settings of its {} effect",
            clip.id,
            clip.clip_type,
            clip.clip_type
        );
    }
}

/// Extracts the item titles and the accelerator slots of the `MenuBar` block, in
/// document order.
fn menu_bar_signature(source: &str, file: &str) -> Vec<String> {
    let start = source
        .find("    MenuBar {")
        .unwrap_or_else(|| panic!("{file} has no MenuBar"));
    let mut depth = 0_i32;
    let mut end = start;
    for (index, character) in source[start..].char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = start + index + 1;
                    break;
                }
            }
            _ => {}
        }
    }
    let block = &source[start..end];
    let mut signature = Vec::new();
    for line in block.lines() {
        if let Some(rest) = line.split_once("title: @tr(\"") {
            let title = rest.1.split_once("\")").expect("closed title").0;
            signature.push(format!("title:{title}"));
        } else if let Some(rest) = line.split_once("menu-shortcuts[") {
            let slot = rest.1.split_once(']').expect("closed slot").0;
            signature.push(format!("shortcut:{slot}"));
        } else if line.trim() == "MenuSeparator { }" {
            signature.push("separator".to_owned());
        }
    }
    signature
}

/// The preview window and the timeline window each declare their own `MenuBar`,
/// because Slint allows one per window and macOS only shows the bar of the
/// focused window. That duplication is only safe while both bars expose the same
/// items in the same order with the same accelerators, which this pins.
#[test]
fn both_windows_declare_the_same_menu_bar() {
    let preview = menu_bar_signature(include_str!("../ui/main.slint"), "ui/main.slint");
    let timeline = menu_bar_signature(include_str!("../ui/timeline.slint"), "ui/timeline.slint");
    assert!(
        preview.len() > 20,
        "the menu bar signature looks truncated: {preview:?}"
    );
    assert_eq!(preview, timeline);
}

#[test]
fn a_recovery_failure_reaches_the_status_line_once_per_distinct_failure() {
    // Nothing to report keeps the status line alone.
    assert_eq!(crate::lifecycle::recovery_failure_status(&[]), "");

    let one = vec!["Operation not permitted (os error 1)".to_owned()];
    let text = crate::lifecycle::recovery_failure_status(&one);
    assert!(
        text.contains("Operation not permitted (os error 1)"),
        "{text}"
    );
    assert!(
        !text.contains("(+"),
        "a single failure has no count: {text}"
    );

    let many = vec![
        "Operation not permitted (os error 1)".to_owned(),
        "No space left on device (os error 28)".to_owned(),
    ];
    let text = crate::lifecycle::recovery_failure_status(&many);
    assert!(text.starts_with("Project recovery failed"), "{text}");
    // The status line has room for the first failure; the rest are counted, and
    // the recovery window still lists every one of them.
    assert!(text.contains("Operation not permitted"), "{text}");
    assert!(
        text.ends_with("(+1)"),
        "the extra failures are counted: {text}"
    );

    // The short status text cannot stand in for the failure list: a second
    // failure that changes under the same count reads the same in the status
    // line, which is why the loop compares the list and the recovery window is
    // refreshed from it.
    let changed_second = vec![
        "Operation not permitted (os error 1)".to_owned(),
        "Input/output error (os error 5)".to_owned(),
    ];
    assert_eq!(
        crate::lifecycle::recovery_failure_status(&changed_second),
        text
    );
    assert_ne!(changed_second, many);
}

/// The timeline menu bar supplies `MenuItem.shortcut`, so an accelerator that
/// stays armed while a text field or a layer dialog owns the keyboard turns
/// Ctrl/Cmd+Z into a project undo behind the user's cursor.
#[test]
fn timeline_accelerators_step_aside_for_every_keyboard_owner() {
    let source = include_str!("../ui/timeline.slint");
    let start = source
        .find("private property <bool> menu-accelerators-enabled:")
        .expect("the timeline declares the accelerator gate");
    let expression = &source[start..start + source[start..].find(';').expect("closed expression")];
    for owner in [
        "context-search-visible",
        "object-picker-visible",
        "insert-layers-visible",
        "shift-layers-visible",
        "zoom-field.has-focus",
    ] {
        assert!(
            expression.contains(owner),
            "the accelerator gate ignores {owner}: {expression}"
        );
    }
}

#[test]
fn the_status_bar_speaks_the_interface_language() {
    use crate::localization::{CURRENT_UI_LANGUAGE, UiLanguage, status_line};

    let message = freya_nle_app::status_message!(
        "Layer {} is locked",
        "图层 {} 已锁定",
        "レイヤー {} はロックされています",
        3
    );
    let rendered = |language: UiLanguage| {
        CURRENT_UI_LANGUAGE.with(|current| current.set(language));
        status_line("unused", Some(&message)).to_string()
    };

    assert_eq!(rendered(UiLanguage::English), "Layer 3 is locked");
    assert_eq!(rendered(UiLanguage::SimplifiedChinese), "图层 3 已锁定");
    assert_eq!(
        rendered(UiLanguage::Japanese),
        "レイヤー {} はロックされています".replace("{}", "3")
    );
    // Text the application layer could not compose - a core error, a path - is
    // shown as it arrived rather than dropped.
    assert_eq!(
        status_line("Operation not permitted", None),
        "Operation not permitted"
    );

    CURRENT_UI_LANGUAGE.with(|current| current.set(UiLanguage::English));
}

#[test]
fn the_command_line_opens_a_project_and_explains_itself() {
    use crate::gpu::{ParsedLaunch, parse_launch_args};

    let parse =
        |arguments: &[&str]| parse_launch_args(arguments.iter().map(|value| value.to_string()));

    // A file manager launches the bundle with the project as the only argument.
    let ParsedLaunch::Run(options) = parse(&["/tmp/demo.aviqtl"]).expect("a path parses") else {
        panic!("a path should run the application");
    };
    assert_eq!(
        options.project_path.as_deref(),
        Some(std::path::Path::new("/tmp/demo.aviqtl"))
    );
    assert_eq!(options.validation_frames, None);

    // --help and --version print instead of launching.
    let ParsedLaunch::Help(help) = parse(&["--help"]).expect("--help parses") else {
        panic!("--help should not launch");
    };
    assert!(help.contains("Usage:"), "{help}");
    assert!(help.contains("--validate-gpu"), "{help}");
    let ParsedLaunch::Help(version) = parse(&["--version"]).expect("--version parses") else {
        panic!("--version should not launch");
    };
    assert!(version.contains(env!("CARGO_PKG_VERSION")), "{version}");

    // The validation gate keeps working, and two projects are refused rather than
    // one of them being silently dropped.
    let ParsedLaunch::Run(options) = parse(&["--validate-gpu", "--frames", "30"]).expect("parses")
    else {
        panic!("the gate runs the application");
    };
    assert_eq!(options.validation_frames, Some(30));
    let error = parse(&["/tmp/a.aviqtl", "/tmp/b.aviqtl"]).expect_err("two projects are refused");
    assert!(error.contains("only one project"), "{error}");
    let error = parse(&["--nope"]).expect_err("an unknown option is refused");
    assert!(error.contains("unknown argument: --nope"), "{error}");
    assert!(
        error.contains("Usage:"),
        "the refusal repeats the usage: {error}"
    );
}

#[test]
fn lowering_the_zoom_limit_clamps_remembered_project_views() {
    use freya_nle_app::settings::SettingsStore;

    i_slint_backend_testing::init_no_event_loop();
    let main = crate::MainWindow::new().expect("preview window");
    let timeline = crate::TimelineWindow::new().expect("timeline window");
    let mut model = ApplicationModel::default();
    model.create_project(ProjectDefaults::default());
    model.remember_timeline_view(10.0, -640.0, -32.0); // 400%
    model.create_project(ProjectDefaults::default());
    model.remember_timeline_view(4.0, -90.0, 0.0); // 200%
    assert!(model.select_project(0));

    let temp = tempfile::tempdir().expect("temporary settings folder");
    let (mut store, _) =
        SettingsStore::load_from(temp.path().join("settings.json"), serde_json::Map::new());
    let mut values = store.snapshot();
    values.insert("timelineZoomMin".to_owned(), json!(10));
    values.insert("timelineZoomMax".to_owned(), json!(100));
    store.apply(values).expect("zoom settings save");

    // The active timeline was at 400%; applying a 100% limit clamps it.
    timeline.set_pixels_per_frame(10.0);
    crate::shortcuts::sync_timeline_zoom_settings(&timeline, &store);
    assert_eq!(timeline.get_pixels_per_frame(), 1.0);

    // Applying settings reconciles the stored view, so the next full window
    // sync keeps the clamp instead of restoring the old 400%.
    crate::shortcuts::reconcile_timeline_zoom(&mut model, &store);
    crate::projection::sync_windows(&main, &timeline, &model);
    assert_eq!(timeline.get_pixels_per_frame(), 1.0);
    assert_eq!(model.current_timeline_view().unwrap().pixels_per_frame, 1.0);
    // The pan is kept while only the zoom is clamped.
    assert_eq!(timeline.get_viewport_x(), -640.0);
    assert_eq!(timeline.get_viewport_y(), -32.0);

    // A project that was inactive during the settings change is reconciled
    // too, so selecting it cannot bring the higher zoom back.
    assert!(model.select_project(1));
    crate::projection::sync_windows(&main, &timeline, &model);
    assert_eq!(timeline.get_pixels_per_frame(), 1.0);
    assert_eq!(model.current_timeline_view().unwrap().pixels_per_frame, 1.0);
    assert_eq!(timeline.get_viewport_x(), -90.0);

    // Even a stale stored zoom is bounded by the active limits when restored.
    model.remember_timeline_view(10.0, -90.0, 0.0);
    crate::projection::sync_windows(&main, &timeline, &model);
    assert_eq!(timeline.get_pixels_per_frame(), 1.0);
}

#[test]
fn dragging_a_builtin_scrollbar_updates_the_remembered_timeline_view() {
    use slint::ComponentHandle;
    use slint::platform::{PointerEventButton::Left, WindowEvent};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let main = crate::MainWindow::new().expect("preview window");
    let timeline = crate::TimelineWindow::new().expect("timeline window");
    let model = Rc::new(RefCell::new(ApplicationModel::default()));
    model
        .borrow_mut()
        .create_project(ProjectDefaults::default());
    {
        let model = model.clone();
        timeline.on_timeline_view_changed(move |pixels, viewport_x, viewport_y| {
            model
                .borrow_mut()
                .remember_timeline_view(pixels, viewport_x, viewport_y);
        });
    }
    // The layer column has its own vertical ScrollView; give it layers so
    // both it and the timeline expose vertical scrollbars.
    timeline.set_layers(slint::ModelRc::new(
        slint::VecModel::<crate::LayerData>::default(),
    ));
    timeline
        .window()
        .set_size(slint::PhysicalSize::new(800, 600));
    timeline.show().expect("show timeline");
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    assert_eq!(timeline.get_viewport_x(), 0.0);

    // The 3600-frame timeline is wider than the 704px editor area, so the
    // built-in ScrollView draws a horizontal scrollbar at the bottom of the
    // timeline area (above the 24px footer). Drag its thumb to the right to
    // scroll further into the timeline.
    let window = timeline.window();
    let y = 600.0 - 24.0 - 7.0;
    let start = slint::LogicalPosition::new(150.0, y);
    let end = slint::LogicalPosition::new(260.0, y);
    window.dispatch_event(WindowEvent::PointerMoved { position: start });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: start,
        button: Left,
    });
    window.dispatch_event(WindowEvent::PointerMoved { position: end });
    window.dispatch_event(WindowEvent::PointerReleased {
        position: end,
        button: Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);

    let scrolled = timeline.get_viewport_x();
    assert!(
        scrolled < -50.0,
        "dragging the horizontal scrollbar should pan the timeline, got {scrolled}"
    );
    let remembered = model
        .borrow()
        .current_timeline_view()
        .expect("view is stored")
        .viewport_x;
    assert!(
        (remembered - scrolled).abs() < 0.01,
        "the scrollbar position must be remembered: timeline {scrolled}, model {remembered}"
    );

    // A full window sync (as triggered by selecting a clip or changing
    // settings) must keep the user's scrollbar position instead of restoring
    // the stale origin and jumping away.
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    assert!(
        (timeline.get_viewport_x() - scrolled).abs() < 0.01,
        "a full sync reverted the scrollbar position to {}",
        timeline.get_viewport_x()
    );

    // The timeline's own vertical scrollbar (at the right edge of the tracks
    // area) reports vertical pans too.
    model.borrow_mut().remember_timeline_view(1.0, 0.0, 0.0);
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    let drag = |x: f32, from_y: f32, to_y: f32| {
        let start = slint::LogicalPosition::new(x, from_y);
        let end = slint::LogicalPosition::new(x, to_y);
        window.dispatch_event(WindowEvent::PointerMoved { position: start });
        window.dispatch_event(WindowEvent::PointerPressed {
            position: start,
            button: Left,
        });
        window.dispatch_event(WindowEvent::PointerMoved { position: end });
        window.dispatch_event(WindowEvent::PointerReleased {
            position: end,
            button: Left,
        });
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    };
    drag(793.0, 100.0, 180.0);
    let scrolled_y = timeline.get_viewport_y();
    assert!(
        scrolled_y < -50.0,
        "dragging the timeline's vertical scrollbar should pan the layers, got {scrolled_y}"
    );
    let remembered_y = model
        .borrow()
        .current_timeline_view()
        .expect("view is stored")
        .viewport_y;
    assert!(
        (remembered_y - scrolled_y).abs() < 0.01,
        "the vertical scrollbar position must be remembered: timeline {scrolled_y}, model {remembered_y}"
    );

    // The layer column's own vertical scrollbar drives the same viewport and
    // reports its drags as well.
    model.borrow_mut().remember_timeline_view(1.0, 0.0, 0.0);
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    drag(89.0, 100.0, 180.0);
    let layer_scrolled_y = timeline.get_viewport_y();
    assert!(
        layer_scrolled_y < -50.0,
        "dragging the layer column scrollbar should pan the layers, got {layer_scrolled_y}"
    );
    let remembered_y = model
        .borrow()
        .current_timeline_view()
        .expect("view is stored")
        .viewport_y;
    assert!(
        (remembered_y - layer_scrolled_y).abs() < 0.01,
        "the layer scrollbar position must be remembered: timeline {layer_scrolled_y}, model {remembered_y}"
    );
}

#[test]
fn automatic_viewport_clamps_update_the_remembered_timeline_view() {
    use slint::ComponentHandle;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let main = crate::MainWindow::new().expect("preview window");
    let timeline = crate::TimelineWindow::new().expect("timeline window");
    let model = Rc::new(RefCell::new(ApplicationModel::default()));
    model
        .borrow_mut()
        .create_project(ProjectDefaults::default());
    {
        let model = model.clone();
        timeline.on_timeline_view_changed(move |pixels, viewport_x, viewport_y| {
            model
                .borrow_mut()
                .remember_timeline_view(pixels, viewport_x, viewport_y);
        });
    }
    timeline.set_layers(slint::ModelRc::new(
        slint::VecModel::<crate::LayerData>::default(),
    ));
    timeline
        .window()
        .set_size(slint::PhysicalSize::new(700, 600));
    timeline.show().expect("show timeline");

    // Pan far right in a narrow window; the offset fits the range.
    model.borrow_mut().remember_timeline_view(1.0, -2000.0, 0.0);
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    assert_eq!(timeline.get_viewport_x(), -2000.0);

    // Widening the window shrinks the scroll range: the ScrollView silently
    // clamps the offset. The project must record the bounded offset.
    timeline
        .window()
        .set_size(slint::PhysicalSize::new(2000, 600));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    let clamped = timeline.get_viewport_x();
    assert!(
        clamped < -1500.0 && clamped > -2000.0,
        "widening should clamp the old -2000 offset, got {clamped}"
    );
    let remembered = model
        .borrow()
        .current_timeline_view()
        .expect("view is stored");
    assert!(
        (remembered.viewport_x - clamped).abs() < 0.01,
        "the clamped offset must reach the model: timeline {clamped}, model {}",
        remembered.viewport_x
    );

    // Narrowing again must not resurrect the stale -2000 offset on the next
    // selection/full sync.
    timeline
        .window()
        .set_size(slint::PhysicalSize::new(700, 600));
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    assert!(
        (timeline.get_viewport_x() - clamped).abs() < 0.01,
        "full sync jumped to stale offset {} instead of {clamped}",
        timeline.get_viewport_x()
    );

    // Shrinking the timeline content also makes a previously valid offset
    // fall outside the new range; the bounded offset is remembered again.
    model.borrow_mut().remember_timeline_view(1.0, -2000.0, 0.0);
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    assert_eq!(timeline.get_viewport_x(), -2000.0);
    timeline.set_duration(1000);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    let shortened = timeline.get_viewport_x();
    assert!(
        shortened > -2000.0 && shortened < 0.0,
        "shrinking the content should clamp the old offset, got {shortened}"
    );
    let remembered = model
        .borrow()
        .current_timeline_view()
        .expect("view is stored");
    assert!(
        (remembered.viewport_x - shortened).abs() < 0.01,
        "the content-clamped offset must reach the model: timeline {shortened}, model {}",
        remembered.viewport_x
    );

    // Vertical offset: with 128 layers the view can be scrolled down.
    timeline
        .window()
        .set_size(slint::PhysicalSize::new(800, 600));
    model.borrow_mut().remember_timeline_view(1.0, 0.0, -800.0);
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    assert_eq!(timeline.get_viewport_y(), -800.0);

    // Shrinking the layer list makes the viewport shorter than the visible
    // layer area, clamping the vertical offset to 0. That clamp must be
    // remembered as well.
    timeline.set_maximum_layers(10);
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    assert_eq!(timeline.get_viewport_y(), 0.0);
    let remembered = model
        .borrow()
        .current_timeline_view()
        .expect("view is stored");
    assert_eq!(
        remembered.viewport_y, 0.0,
        "the clamped vertical offset must reach the model"
    );
    crate::projection::sync_windows(&main, &timeline, &model.borrow());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    assert_eq!(timeline.get_viewport_y(), 0.0);
}
