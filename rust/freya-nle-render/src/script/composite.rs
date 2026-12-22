//! ExEdit blends not expressible by a single tiny-skia paint.
use super::*;

pub(super) fn needs_scratch(mode: ScriptBlend) -> bool {
    matches!(
        mode,
        ScriptBlend::AlphaAdd
            | ScriptBlend::AlphaMax
            | ScriptBlend::AlphaSub
            | ScriptBlend::AlphaAdd2
            | ScriptBlend::Subtract
            | ScriptBlend::Luma
            | ScriptBlend::ColorDifference
    )
}

pub(super) fn stamp(
    canvas: &mut Pixmap,
    draw: &ScriptDraw,
    center: Point,
    bounds: Rect,
    (free, work): (usize, &mut usize),
    paint: &dyn Fn(&mut Pixmap, Point) -> Result<(), ScriptRasterError>,
) -> Result<(), ScriptRasterError> {
    // Only rasterize the transformed footprint plus an antialiasing margin.
    let rect = bounds
        .transform(draw_transform(draw, center))
        .ok_or(ScriptRasterError::InvalidDimensions)?;
    let left = (rect.left().floor() - 1.0) as u32;
    let top = (rect.top().floor() - 1.0) as u32;
    let right = ((rect.right().ceil() + 1.0) as u32).min(canvas.width());
    let bottom = ((rect.bottom().ceil() + 1.0) as u32).min(canvas.height());
    if right <= left || bottom <= top {
        return Ok(());
    }
    let mut source = new_buffer(right - left, bottom - top, free.min(*work))?;
    *work -= source.data().len();
    paint(
        &mut source,
        Point::from_xy(center.x - left as f32, center.y - top as f32),
    )?;
    let stride = canvas.width() as usize * 4;
    for (y, row) in source
        .data()
        .chunks_exact(source.width() as usize * 4)
        .enumerate()
    {
        let start = (top as usize + y) * stride + left as usize * 4;
        let destination = &mut canvas.data_mut()[start..start + row.len()];
        for (src, dst) in row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(destination.as_chunks_mut::<4>().0)
        {
            if src[3] != 0 {
                composite(draw.blend, *src, dst);
            }
        }
    }
    Ok(())
}

/// Inputs and output are premultiplied. Colour weights use the unclamped
/// sum even if the output alpha saturates or takes the larger input.
fn composite(mode: ScriptBlend, src: [u8; 4], dst: &mut [u8; 4]) {
    if matches!(
        mode,
        ScriptBlend::Subtract | ScriptBlend::Luma | ScriptBlend::ColorDifference
    ) {
        blend_overlap(mode, src, dst);
        return;
    }
    let (s, d) = (u32::from(src[3]), u32::from(dst[3]));
    if mode == ScriptBlend::AlphaSub {
        if d == 0 {
            return;
        }
        let alpha = d.saturating_sub(s);
        for c in &mut dst[..3] {
            *c = ((u32::from(*c) * alpha + d / 2) / d) as u8;
        }
        dst[3] = alpha as u8;
        return;
    }
    let alpha = if mode == ScriptBlend::AlphaMax {
        s.max(d)
    } else {
        (s + d).min(255)
    };
    let weight = if mode == ScriptBlend::AlphaAdd2 {
        255 - s
    } else {
        255
    };
    let sum = s * 255 + d * weight;
    for i in 0..3 {
        let color = u32::from(src[i]) * 255 + u32::from(dst[i]) * weight;
        dst[i] = ((color * alpha + sum / 2) / sum).min(alpha) as u8;
    }
    dst[3] = alpha as u8;
}

/// Use straight colour only where the two images overlap. Keep source-only
/// and backdrop-only coverage premultiplied, including antialiased edges.
fn blend_overlap(mode: ScriptBlend, src: [u8; 4], dst: &mut [u8; 4]) {
    if dst[3] == 0 {
        *dst = src;
        return;
    }
    let (s, d) = (f32::from(src[3]), f32::from(dst[3]));
    let delta = [0, 1, 2].map(|i| f32::from(src[i]) / s - f32::from(dst[i]) / d);
    let y = 0.299 * delta[0] + 0.587 * delta[1] + 0.114 * delta[2];
    let overlap = s * d / 255.0;
    let alpha = (s + d - overlap).round();
    for i in 0..3 {
        let (a, b) = (f32::from(src[i]), f32::from(dst[i]));
        let mixed = match mode {
            ScriptBlend::Subtract => (-delta[i]).max(0.0),
            ScriptBlend::Luma => b / d + y,
            ScriptBlend::ColorDifference => a / s - y,
            _ => unreachable!(),
        };
        dst[i] = (a * (1.0 - d / 255.0) + b * (1.0 - s / 255.0) + mixed * overlap)
            .round()
            .clamp(0.0, alpha) as u8;
    }
    dst[3] = alpha as u8;
}
