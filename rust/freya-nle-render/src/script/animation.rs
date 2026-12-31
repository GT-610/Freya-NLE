//! Execute the visual prefix that needs the decoded object, in stack order.

use super::{
    MAX_BUFFER_BYTES, RetryInputs, ScriptFrameBuffer, render_sequence, resource_pixmap,
    straight_alpha_rgba, with_media,
};
use crate::TextRasterizer;
use freya_nle_core::api::{AnimationRasterPlan, AnimationStep, EvaluatedTransform};
use freya_nle_core::exo::{
    ScriptAnimationBatch, ScriptBufferTransfer, ScriptDrawBudget, ScriptDrawError,
    ScriptDrawOutput, ScriptPixels, ScriptResource,
};
use freya_nle_media::VideoFrame;
use std::sync::Arc;

/// The caller retains the original frame and GPU passes until the whole
/// prefix succeeds. In particular a failed retry must not publish its writes.
/// `Ok(None)` means the prefix intentionally removed all pixels of the object.
pub fn rasterize_animation(
    plan: &AnimationRasterPlan,
    frame: &VideoFrame,
    logical_size: Option<(u32, u32)>,
    text: &TextRasterizer,
) -> Result<Option<(VideoFrame, EvaluatedTransform)>, String> {
    let mut backdrop = ScriptFrameBuffer::default();
    let result = rasterize_animation_with_frame(plan, frame, logical_size, text, &mut backdrop)?;
    if backdrop.overlay.is_some() {
        return Err("screen pixel writes require a frame destination".into());
    }
    Ok(result)
}

pub fn rasterize_animation_with_frame(
    plan: &AnimationRasterPlan,
    frame: &VideoFrame,
    logical_size: Option<(u32, u32)>,
    text: &TextRasterizer,
    backdrop: &mut ScriptFrameBuffer<'_>,
) -> Result<Option<(VideoFrame, EvaluatedTransform)>, String> {
    let previous = backdrop.overlay.clone();
    let result = run_animation(plan, frame, logical_size, text, backdrop);
    if result.is_err() {
        backdrop.overlay = previous;
    }
    result
}

/// Retain only the inputs of completed entries. Replaying their Lua (never
/// their render passes) restores tables, closures and random streams on retry.
struct ReplayEntry<'a> {
    step: &'a AnimationStep,
    image: Arc<ScriptPixels>,
    inputs: RetryInputs,
}

impl ReplayEntry<'_> {
    fn seed(
        &self,
        batch: &mut ScriptAnimationBatch,
        budget: &ScriptDrawBudget,
    ) -> Result<(), String> {
        for seed in &self.step.state_prefix {
            match seed
                .script
                .evaluate_animation_entry(batch, budget, seed.size)
            {
                Ok(_) => {}
                Err(ScriptDrawError::Runtime(_) | ScriptDrawError::Unsupported(_))
                    if seed.failed => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(())
    }

    fn evaluate(
        &self,
        batch: &mut ScriptAnimationBatch,
        budget: &ScriptDrawBudget,
    ) -> Result<ScriptDrawOutput, ScriptDrawError> {
        self.step.script.evaluate_animation_batch(
            batch,
            budget,
            self.image.clone(),
            self.inputs.object.clone(),
            &self.inputs.frames,
        )
    }
}

fn run_animation(
    plan: &AnimationRasterPlan,
    frame: &VideoFrame,
    logical_size: Option<(u32, u32)>,
    text: &TextRasterizer,
    backdrop: &mut ScriptFrameBuffer<'_>,
) -> Result<Option<(VideoFrame, EvaluatedTransform)>, String> {
    let (w, h) = logical_size.unwrap_or((frame.width, frame.height));
    let max = freya_nle_core::exo::MAX_SCRIPT_DIMENSION as u32;
    if w == 0
        || h == 0
        || w > frame.width
        || h > frame.height
        || w > max
        || h > max
        || u64::from(frame.width) * u64::from(frame.height) != (frame.rgba.len() / 4) as u64
        || !frame.rgba.len().is_multiple_of(4)
    {
        return Err("invalid animation image dimensions".into());
    }
    // Shape rasters include a transparent gutter which is not part of obj.w/h.
    let x = ((frame.width - w) / 2) as usize * 4;
    let y = ((frame.height - h) / 2) as usize;
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for row in frame
        .rgba
        .chunks_exact(frame.width as usize * 4)
        .skip(y)
        .take(h as usize)
    {
        rgba.extend_from_slice(&row[x..x + w as usize * 4]);
    }
    let mut image = Arc::new(ScriptPixels {
        width: w.into(),
        height: h.into(),
        rgba,
    });
    let budget = with_media(ScriptDrawBudget::for_raster(), text);
    let mut batch = ScriptAnimationBatch::default();
    let mut history: Vec<ReplayEntry<'_>> = Vec::new();
    let mut remaining = MAX_BUFFER_BYTES;
    let mut delta = EvaluatedTransform::default();
    for step in &plan.scripts {
        remaining = remaining
            .checked_sub(image.rgba.len())
            .ok_or("animation pixel budget exceeded")?;
        let script = &step.script;
        if step.reset_state {
            history.clear();
            batch = ScriptAnimationBatch::default();
        }
        let mut entry = ReplayEntry {
            step,
            image,
            inputs: RetryInputs::default(),
        };
        let mut output = loop {
            entry.seed(&mut batch, &budget)?;
            match entry.evaluate(&mut batch, &budget) {
                Ok(output) => break output,
                Err(error) => {
                    entry
                        .inputs
                        .resolve(error, script, &budget, text, backdrop, &mut remaining)?
                }
            }
            // Pixel/audio requests abort Lua mid-entry. Never resume from its
            // partial mutations or read the backdrop again for earlier steps.
            batch = ScriptAnimationBatch::default();
            for previous in &history {
                previous.seed(&mut batch, &budget)?;
                previous
                    .evaluate(&mut batch, &budget)
                    .map_err(|e| e.to_string())?;
            }
        };
        history.push(entry);
        let screen = (script.screen.0 as u32, script.screen.1 as u32);
        let implicit = output.implicit_draw.then(|| output.draws.pop()).flatten();
        if implicit.is_some() && !step.replay {
            let mutation = ScriptDrawOutput {
                transform: output.transform,
                ..Default::default()
            };
            delta = delta
                .checked_script_animation(&mutation)
                .ok_or("invalid animation transform")?;
            delta.pivot_x += output.transform.cx as f32;
            delta.pivot_y += output.transform.cy as f32;
            if !delta.pivot_x.is_finite() || !delta.pivot_y.is_finite() {
                return Err("invalid animation centre".into());
            }
        }
        // Direct screen writes still take effect when the final object is a
        // pixel snapshot or figure and would bypass sequence playback below.
        if let Some(draw) = &implicit
            && !matches!(draw.resource, Some(ScriptResource::Buffer { .. }))
            && output
                .buffer_ops
                .iter()
                .any(|op| matches!(op.transfer, ScriptBufferTransfer::WriteFrame(_)))
        {
            render_sequence(
                &output.draws,
                &output.buffer_ops,
                remaining,
                screen,
                text,
                frame.timestamp_seconds,
                backdrop,
            )
            .map_err(|e| e.to_string())?;
        }
        // Avoid premultiplying and rounding the untouched pixels of a direct
        // write, especially low-alpha colours and hidden RGB at alpha zero.
        if let Some(ScriptResource::Pixels(pixels)) =
            implicit.as_ref().and_then(|d| d.resource.as_ref())
        {
            image = Arc::clone(pixels);
            continue;
        }
        let map = match implicit {
            Some(draw) => match draw.resource {
                Some(ScriptResource::Buffer { name }) => {
                    let mut rendered = render_sequence(
                        &output.draws,
                        &output.buffer_ops,
                        remaining,
                        screen,
                        text,
                        frame.timestamp_seconds,
                        backdrop,
                    )
                    .map_err(|e| e.to_string())?;
                    let Some(map) = rendered
                        .buffers
                        .remove(&name)
                        .ok_or("animation buffer has no image")?
                    else {
                        image = Arc::new(ScriptPixels::empty());
                        continue;
                    };
                    map
                }
                Some(resource) => resource_pixmap(
                    &resource,
                    text,
                    frame.timestamp_seconds,
                    &draw.font,
                    remaining,
                )
                .map_err(|e| e.to_string())?
                .ok_or("animation resource has no image")?,
                None => return Err("animation has no object".into()),
            },
            None if output.draws.is_empty()
                && !output
                    .buffer_ops
                    .iter()
                    .any(|op| matches!(op.transfer, ScriptBufferTransfer::WriteFrame(_))) =>
            {
                return Err("animation produced no image".into());
            }
            None => {
                render_sequence(
                    &output.draws,
                    &output.buffer_ops,
                    remaining,
                    screen,
                    text,
                    frame.timestamp_seconds,
                    backdrop,
                )
                .map_err(|e| e.to_string())?
                .canvas
            }
        };
        image = Arc::new(ScriptPixels {
            width: map.width().into(),
            height: map.height().into(),
            rgba: straight_alpha_rgba(map.data()),
        });
    }
    drop(history);
    drop(batch);
    let image = Arc::unwrap_or_clone(image);
    if image.is_empty() {
        return Ok(None);
    }
    Ok(Some((
        VideoFrame {
            revision: freya_nle_media::next_frame_revision(),
            width: image.width as u32,
            height: image.height as u32,
            rgba: image.rgba,
            timestamp_seconds: frame.timestamp_seconds,
        },
        plan.transform_delta(delta),
    )))
}
