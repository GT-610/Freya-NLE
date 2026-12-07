//! Run with `cargo bench --manifest-path rust/Cargo.toml -p freya-nle --bench editor`.

use freya_nle_app::selection::SelectionBox;
use freya_nle_app::{ProjectSession, WorkspaceModel};
use freya_nle_core::api::{TimelineCommand, TimelineState};
use freya_nle_preview::PreviewPlanner;
use serde_json::json;
use std::hint::black_box;
use std::time::Instant;

const CLIPS_PER_SCENE: i32 = 3_000;
const SCENE_COUNT: i32 = 3;
const CLIP_ID: i32 = CLIPS_PER_SCENE / 2;
const FRAME: i32 = CLIP_ID * 4;
const SAMPLES: usize = 7;

fn main() {
    let fixture = project_json();
    let mut state = TimelineState::from_json(&fixture).unwrap();
    let transaction = state.plan(move_clip()).unwrap();
    measure("apply + undo", 32, || {
        state.apply(black_box(&transaction)).unwrap();
        state.undo(black_box(&transaction)).unwrap();
    });

    let mut workspace = WorkspaceModel::new(ProjectSession::from_json(&fixture).unwrap());
    measure("workspace edit + undo", 32, || {
        assert!(workspace.execute(black_box(move_clip())));
        assert!(workspace.undo());
    });

    workspace.preview_box_selection(SelectionBox {
        frame_a: 0,
        frame_b: i32::MAX,
        layer_a: 0,
        layer_b: 95,
        additive: false,
    });
    measure("timeline rows with midpoints", 24, || {
        let clips = workspace.timeline_clips();
        for clip in &clips {
            black_box(workspace.clip_midpoints(clip.id));
        }
        black_box(clips);
    });

    let document = workspace.document();
    let mut planner = PreviewPlanner::new(document, None);
    measure("refresh preview plans + build scene", 12, || {
        planner.rebuild_with_media_directory(black_box(document), None);
        black_box(planner.build(document, 1, FRAME).unwrap());
    });
    measure("build scene with warm plans", 128, || {
        black_box(planner.build(black_box(document), 1, FRAME).unwrap());
    });
}

fn move_clip() -> TimelineCommand {
    TimelineCommand::UpdateClipGeometry {
        clip_id: CLIP_ID,
        layer: CLIP_ID % 96,
        start: FRAME + 1,
        duration: 80,
    }
}

fn measure(label: &str, iterations: usize, mut operation: impl FnMut()) {
    for _ in 0..3 {
        operation();
    }
    let mut samples = [0.0; SAMPLES];
    for sample in &mut samples {
        let start = Instant::now();
        for _ in 0..iterations {
            operation();
        }
        *sample = start.elapsed().as_secs_f64() * 1_000.0 / iterations as f64;
    }
    samples.sort_by(f64::total_cmp);
    println!("{label:<39} {:>9.3} ms/op", samples[SAMPLES / 2]);
}

fn project_json() -> Vec<u8> {
    let scenes: Vec<_> = (1..=SCENE_COUNT)
        .map(|id| json!({"id": id, "name": format!("Scene {id}"), "duration": 13_000}))
        .collect();
    let clips: Vec<_> = (1..=SCENE_COUNT)
        .flat_map(|scene_id| {
            (1..=CLIPS_PER_SCENE).map(move |index| {
                json!({
                    "id": (scene_id - 1) * CLIPS_PER_SCENE + index,
                    "sceneId": scene_id,
                    "type": "text",
                    "start": index * 4, "duration": 80, "layer": index % 96,
                    "midpoints": [20, 40, 60],
                    "effects": [
                        {"id": "text", "name": "Text", "enabled": true,
                         "params": {"text": format!("Subtitle for clip {index}"), "size": 42}},
                        {"id": "transform", "name": "Transform", "enabled": true,
                         "params": {"x": 0.0, "y": 10.0},
                         "keyframes": {"x": {
                             "start": {"frame": 0, "value": 0.0, "interp": "linear"},
                             "points": [
                                 {"frame": 20, "value": 15.0, "interp": "linear"},
                                 {"frame": 60, "value": 5.0, "interp": "linear"}
                             ]
                         }}}
                    ]
                })
            })
        })
        .collect();
    serde_json::to_vec(&json!({"version": 3, "scenes": scenes, "clips": clips})).unwrap()
}
