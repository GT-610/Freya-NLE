//! CPU filters for script-local images. Buffers hold premultiplied RGBA;
//! filters using classic signed YC convert at their boundaries.

use super::{MAX_RASTER_DIMENSION, Pixmap, ScriptRasterError, new_buffer};
use freya_nle_core::exo::{ScriptFilter, ScriptPixel, ScriptYc};

mod bevel;
mod edges;
mod glow;
mod mask;
mod noise;
mod polar;
mod radial;
mod raster;
mod sharpen;

pub(super) fn apply(
    mut image: Pixmap,
    filter: ScriptFilter,
    screen: (u32, u32),
    available: usize,
    work: &mut usize,
) -> Result<Option<Pixmap>, ScriptRasterError> {
    let (w, h) = filter.dimensions(image.width(), image.height());
    if w == 0 || h == 0 {
        return Ok(None);
    }
    if w.max(h) > MAX_RASTER_DIMENSION as u32 {
        return Err(ScriptRasterError::InvalidDimensions);
    }
    if let ScriptFilter::ImageLoop { count, .. } = filter {
        let [nx, ny] = count.map(|n| n.clamp(1, 400));
        // If the grid would overflow, resample just one tile before copying.
        // Its float workspace is released before we allocate the grid.
        image = resize_smooth(image, w / nx, h / ny, available, work)?;
    }
    let bytes = w as usize * h as usize * 4;
    let extra = match filter {
        ScriptFilter::Noise(n) if n.strength == 0 => return Ok(Some(image)),
        ScriptFilter::Glow(g) if g.intensity == 0 => return Ok(Some(image)),
        ScriptFilter::Glow(_) => glow::scratch_bytes(w as usize, h as usize),
        ScriptFilter::RadialBlur(r) if r.strength == 0 => return Ok(Some(image)),
        ScriptFilter::RadialBlur(_) => bytes + image.data().len() / 4 * size_of::<ScriptYc>(),
        ScriptFilter::EdgeDetection { gain: 0, .. } => 0,
        ScriptFilter::EdgeDetection { .. } => edges::scratch_bytes(w, h),
        ScriptFilter::Bevel { width, height, .. } if width == 0 || height == 0 || w.min(h) < 2 => {
            return Ok(Some(image));
        }
        ScriptFilter::Sharpen { strength: 0, .. } | ScriptFilter::Sharpen { radius: 0, .. } => {
            return Ok(Some(image));
        }
        ScriptFilter::Sharpen { .. } => sharpen::scratch_bytes(w as usize, h as usize),
        ScriptFilter::Mask(m) => {
            mask::apply(&mut image, m, screen, available, work)?;
            return Ok(Some(image));
        }
        ScriptFilter::Mirror { direction, .. }
            if !ScriptFilter::mirror_fits(direction, image.width(), image.height()) =>
        {
            return Ok(Some(image));
        }
        ScriptFilter::Resize { .. } if (w, h) == (image.width(), image.height()) => {
            return Ok(Some(image));
        }
        ScriptFilter::Resize { nearest: true, .. } => bytes,
        ScriptFilter::Resize { .. } => {
            return resize_smooth(image, w, h, available, work).map(Some);
        }
        ScriptFilter::Blur { radius: 0, .. } => 0,
        // Output pixmap, one float pixel per destination and a reusable scanline.
        ScriptFilter::Blur { .. } => {
            bytes + (bytes / 4 + w.max(h) as usize) * size_of::<[f32; 4]>()
        }
        ScriptFilter::Border { .. } if w == image.width() => return Ok(Some(image)),
        ScriptFilter::Border { .. } => bytes + image.width() as usize * size_of::<u32>(),
        ScriptFilter::BorderBlur { radius: 0, .. } => return Ok(Some(image)),
        ScriptFilter::BorderBlur { alpha: true, .. } => bytes / 4 * size_of::<u16>(),
        ScriptFilter::BorderBlur { radius, aspect, .. } => {
            ScriptFilter::border_radii(radius, aspect, w, h).0 as usize * size_of::<u32>()
        }
        ScriptFilter::Polar { .. }
            if ScriptFilter::polar_band(image.width(), image.height()) == 0 =>
        {
            return Ok(Some(image));
        }
        ScriptFilter::Raster { .. } if (w, h) == (image.width(), image.height()) => {
            return Ok(Some(image));
        }
        ScriptFilter::QuarterTurns(1 | 3)
        | ScriptFilter::Raster { .. }
        | ScriptFilter::Polar { .. }
        | ScriptFilter::ImageLoop { .. }
        | ScriptFilter::Mirror { .. }
        | ScriptFilter::Clip { .. }
        | ScriptFilter::Expand { .. }
        | ScriptFilter::DirectionalBlur { .. }
        | ScriptFilter::RgbSplit(_) => bytes,
        _ => 0,
    };
    if image.data().len() + extra > available {
        return Err(ScriptRasterError::BufferBudget);
    }
    // Glow revisits both axes for all six levels, reusing the same planes.
    let cost = if matches!(filter, ScriptFilter::Glow(_)) {
        bytes * 12
    } else {
        bytes
    };
    *work = work
        .checked_sub(extra.max(cost))
        .ok_or(ScriptRasterError::BufferBudget)?;
    match filter {
        ScriptFilter::QuarterTurns(turns @ (1 | 3)) => {
            let mut dest = new_buffer(w, h, bytes)?;
            let src = image.data().as_chunks::<4>().0;
            // Each output row is a source column. Read from the bottom for
            // clockwise turns, and from the right for counterclockwise turns.
            let (w, h) = (w as usize, h as usize);
            for (y, row) in dest
                .data_mut()
                .as_chunks_mut::<4>()
                .0
                .chunks_exact_mut(w)
                .enumerate()
            {
                for (x, pixel) in row.iter_mut().enumerate() {
                    *pixel = if turns == 1 {
                        src[(w - 1 - x) * h + y]
                    } else {
                        src[x * h + (h - 1 - y)]
                    };
                }
            }
            image = dest;
        }
        ScriptFilter::QuarterTurns(2) => image.data_mut().as_chunks_mut::<4>().0.reverse(),
        ScriptFilter::QuarterTurns(_) => (),
        ScriptFilter::Mask(_) => unreachable!("mask owns its variable-size workspace"),
        ScriptFilter::Border { blur, color, .. } => {
            let mut dest = new_buffer(w, h, bytes)?;
            border(&image, &mut dest, blur, color);
            image = dest;
        }
        ScriptFilter::Raster {
            height,
            speed,
            time,
            vertical,
            random,
            ..
        } => {
            let mut dest = new_buffer(w, h, bytes)?;
            raster::apply(&image, &mut dest, height, speed, time, vertical, random);
            image = dest;
        }
        ScriptFilter::Polar {
            inner,
            angle,
            spiral,
            ..
        } => {
            let mut dest = new_buffer(w, h, bytes)?;
            polar::project(&image, &mut dest, inner.min(2000), angle, spiral, work)?;
            image = dest;
        }
        ScriptFilter::Glow(g) => glow::apply(&mut image, g),
        ScriptFilter::RadialBlur(r) => {
            let mut dest = new_buffer(w, h, bytes)?;
            radial::apply(&image, &mut dest, r, work)?;
            image = dest;
        }
        ScriptFilter::ImageLoop { offset: [x, y], .. } => {
            let mut dest = new_buffer(w, h, bytes)?;
            let (tw, th) = (image.width() as usize, image.height() as usize);
            let dx = x.rem_euclid(tw as i32) as usize * 4;
            let dy = y.rem_euclid(th as i32) as usize;
            // Split only the first tile of each row at the wrap point. All
            // other tiles are byte-identical, including their coverage.
            for (i, row) in dest.data_mut().chunks_exact_mut(w as usize * 4).enumerate() {
                let start = (i + dy) % th * tw * 4;
                let (left, right) = image.data()[start..start + tw * 4].split_at(dx);
                let (first, rest) = row.split_at_mut(tw * 4);
                first[..right.len()].copy_from_slice(right);
                first[right.len()..].copy_from_slice(left);
                for tile in rest.chunks_exact_mut(tw * 4) {
                    tile.copy_from_slice(first);
                }
            }
            image = dest;
        }
        ScriptFilter::Mirror {
            direction,
            transparency,
            fade,
            ..
        } => {
            let mut dest = new_buffer(w, h, bytes)?;
            mirror(&image, &mut dest, direction, transparency, fade, screen);
            image = dest;
        }
        ScriptFilter::Resize { .. } => {
            let (sw, sh) = (image.width(), image.height());
            let mut dest = new_buffer(w, h, bytes)?;
            let src = image.data().as_chunks::<4>().0;
            // Classic's no-interpolation path samples from the upper left,
            // not the centre of the destination pixel.
            for (y, row) in dest.data_mut().chunks_exact_mut(w as usize * 4).enumerate() {
                let offset = (y as u32 * sh / h) * sw;
                for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    *pixel = src[(offset + x as u32 * sw / w) as usize];
                }
            }
            image = dest;
        }
        ScriptFilter::RgbSplit(split) => {
            let displacement = split.displacement();
            if displacement == [0, 0] {
                return Ok(Some(image));
            }
            let offsets = freya_nle_core::exo::ScriptRgbSplit::offsets(displacement, split.mode);
            let [px, py] = displacement.map(i32::abs);
            let mut dest = new_buffer(w, h, bytes)?;
            let src = image.data().as_chunks::<4>().0;
            let sample = |x: i32, y: i32| {
                if (x as u32) < image.width() && (y as u32) < image.height() {
                    src[y as usize * image.width() as usize + x as usize]
                } else {
                    [0; 4]
                }
            };
            for (row, pixels) in dest.data_mut().chunks_exact_mut(w as usize * 4).enumerate() {
                let y = row as i32 - py;
                for (col, p) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let x = col as i32 - px;
                    let base = sample(x, y);
                    let shifted = offsets.map(|[dx, dy]| sample(x + dx, y + dy));
                    let mix =
                        |a: u8, b: f32| f32::from(a) * (1.0 - split.strength) + b * split.strength;
                    let alpha = mix(
                        base[3],
                        shifted.iter().map(|s| f32::from(s[3])).sum::<f32>() / 3.0,
                    );
                    p[3] = alpha.round() as u8;
                    // A normalizes straight RGB by the sum of coverages capped
                    // at one. B uses their mean, retaining brighter fringes.
                    let scale = if split.mode < 3 {
                        (alpha / 255.0).max(1.0 / 3.0)
                    } else {
                        1.0
                    };
                    for i in 0..3 {
                        p[i] = (mix(base[i], f32::from(shifted[i][i])) * scale)
                            .min(alpha)
                            .round() as u8;
                    }
                }
            }
            image = dest;
        }
        ScriptFilter::DirectionalBlur {
            radius,
            angle,
            fixed,
        } => {
            if radius == 0 {
                return Ok(Some(image));
            }
            let (step, half) = crate::effects::directional_kernel(radius, angle);
            // Merge repeated coordinates on oversampled lines before charging work.
            let mut taps = Vec::<([i32; 2], u32)>::new();
            for i in -half..=half {
                let pos = step.map(|v| (v * i + 32768) >> 16);
                if let Some((last, n)) = taps.last_mut()
                    && *last == pos
                {
                    *n += 1;
                } else {
                    taps.push((pos, 1));
                }
            }
            *work = work
                .checked_sub(bytes.saturating_mul(taps.len() - 1))
                .ok_or(ScriptRasterError::BufferBudget)?;
            let mut dest = new_buffer(w, h, bytes)?;
            let pad = if fixed { 0 } else { radius.min(500) as i32 };
            let src = image.data().as_chunks::<4>().0;
            for (y, row) in dest.data_mut().chunks_exact_mut(w as usize * 4).enumerate() {
                for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let mut sum = [0u32; 4];
                    let mut count = 0;
                    for &([dx, dy], weight) in &taps {
                        let sx = (x as i32 - pad + dx) as u32;
                        let sy = (y as i32 - pad + dy) as u32;
                        if sx < image.width() && sy < image.height() {
                            count += weight;
                            let sample = src[(sy * image.width() + sx) as usize];
                            for i in 0..4 {
                                sum[i] += u32::from(sample[i]) * weight;
                            }
                        }
                    }
                    if !fixed {
                        count = (2 * half + 1) as u32;
                    }
                    *pixel = sum.map(|v| ((v + count / 2) / count) as u8);
                }
            }
            image = dest;
        }
        ScriptFilter::LumaKey {
            threshold,
            feather,
            mode,
        } => {
            // Threshold is the fully retained end of the ramp. Both band
            // modes use feather as a half-width; mode 3 has hard edges.
            for p in image.data_mut().as_chunks_mut::<4>().0 {
                if p[3] == 0 {
                    continue;
                }
                let [r, g, b] = [p[0], p[1], p[2]].map(|v| f32::from(v) / f32::from(p[3]));
                let dy = (4096.0 * (0.299 * r + 0.587 * g + 0.114 * b)).round() - threshold as f32;
                let distance = match mode {
                    0 => dy,
                    1 => -dy,
                    _ => -dy.abs(),
                };
                let coverage = if feather == 0 || mode == 3 {
                    f32::from(distance >= -(feather as f32))
                } else {
                    (1.0 + distance / feather as f32).clamp(0.0, 1.0)
                };
                for channel in p {
                    *channel = (f32::from(*channel) * coverage).round() as u8;
                }
            }
        }
        ScriptFilter::ColorCorrection(c) => correct_color(&mut image, c.coefficients()),
        ScriptFilter::EdgeDetection {
            gain,
            threshold,
            luma,
            alpha,
            color,
        } => {
            edges::apply(&mut image, gain, threshold, luma, alpha, color);
        }
        ScriptFilter::Bevel {
            width,
            height,
            angle,
        } => bevel::apply(&mut image, width, height, angle, work)?,
        ScriptFilter::Sharpen { strength, radius } => sharpen::apply(&mut image, strength, radius),
        ScriptFilter::Noise(n) => {
            // All but the raw grid accumulate six noise octaves in place.
            if n.kind != 3 {
                *work = work
                    .checked_sub(bytes.saturating_mul(5))
                    .ok_or(ScriptRasterError::BufferBudget)?;
            }
            noise::apply(&mut image, n);
        }
        ScriptFilter::Gradient(g) => gradient(&mut image, g),
        ScriptFilter::Monochrome {
            color,
            strength,
            preserve_luma,
        } => {
            let rgb = [(color >> 16) as u8, (color >> 8) as u8, color as u8]
                .map(|v| f32::from(v) / 255.0);
            for p in image.data_mut().as_chunks_mut::<4>().0 {
                let alpha = f32::from(p[3]);
                let delta = [0, 1, 2].map(|c| rgb[c] * alpha - f32::from(p[c]));
                // Subtracting the change in Y leaves just the two chroma
                // changes. All three deltas are still premultiplied.
                let dy = if preserve_luma {
                    0.299 * delta[0] + 0.587 * delta[1] + 0.114 * delta[2]
                } else {
                    0.0
                };
                for c in 0..3 {
                    p[c] = (f32::from(p[c]) + strength * (delta[c] - dy))
                        .round()
                        .clamp(0.0, alpha) as u8;
                }
            }
        }
        ScriptFilter::Invert {
            flip_x,
            flip_y,
            luma,
            chroma,
            alpha,
        } => {
            let pixels = image.data_mut().as_chunks_mut::<4>().0;
            // Reversing the whole array flips both axes, leaving at most
            // one row-local reversal to perform. No extra image is needed.
            if flip_y {
                pixels.reverse();
            }
            if flip_x != flip_y {
                for row in pixels.chunks_exact_mut(w as usize) {
                    row.reverse();
                }
            }
            if luma || chroma || alpha {
                for pixel in pixels {
                    let old = f32::from(pixel[3]);
                    if alpha {
                        pixel[3] = 255 - pixel[3];
                    }
                    let new = f32::from(pixel[3]);
                    // Work in straight colour before applying the new opacity.
                    // Fully transparent premultiplied pixels have no stored RGB.
                    let rgb = [pixel[0], pixel[1], pixel[2]].map(|v| f32::from(v) / old.max(1.0));
                    let y = 0.299 * rgb[0] + 0.587 * rgb[1] + 0.114 * rgb[2];
                    let light = if luma { 1.0 - y } else { y };
                    for (out, value) in pixel.iter_mut().zip(rgb) {
                        let delta = if chroma { y - value } else { value - y };
                        *out = ((light + delta).clamp(0.0, 1.0) * new).round() as u8;
                    }
                }
            }
        }
        ScriptFilter::DiagonalClip {
            center,
            angle,
            width,
            blur,
        } => {
            let [nx, ny] = ScriptFilter::clip_normal(angle);
            let x0 = 0.5 - w as f32 * 0.5 - center[0];
            let y0 = 0.5 - h as f32 * 0.5 - center[1];
            for (y, row) in image
                .data_mut()
                .chunks_exact_mut(4 * w as usize)
                .enumerate()
            {
                let dy = (y0 + y as f32) * ny;
                for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let d = (x0 + x as f32) * nx + dy;
                    let edge = if width == 0.0 {
                        d
                    } else {
                        width.signum() * (width.abs() * 0.5 - d.abs())
                    };
                    let coverage = if blur > 0.0 {
                        (0.5 + edge / blur).clamp(0.0, 1.0)
                    } else {
                        f32::from(edge >= 0.0)
                    };
                    for channel in pixel {
                        *channel = (f32::from(*channel) * coverage).round() as u8;
                    }
                }
            }
        }
        ScriptFilter::Expand {
            left, top, fill, ..
        } => {
            let (sw, sh) = (image.width(), image.height());
            let left = left.min(w - sw);
            let top = top.min(h - sh);
            let mut dest = new_buffer(w, h, bytes)?;
            copy_rows(&image, &mut dest, (0, 0), (left, top), (sw, sh));
            if fill {
                let stride = w as usize * 4;
                let start = top as usize * stride;
                let end = start + sh as usize * stride;
                let data = dest.data_mut();
                for row in data[start..end].chunks_exact_mut(stride) {
                    let row = row.as_chunks_mut::<4>().0;
                    let (before, rest) = row.split_at_mut(left as usize);
                    let (src, after) = rest.split_at_mut(sw as usize);
                    before.fill(src[0]);
                    after.fill(src[src.len() - 1]);
                }
                for offset in (0..start).step_by(stride) {
                    data.copy_within(start..start + stride, offset);
                }
                for offset in (end..data.len()).step_by(stride) {
                    data.copy_within(end - stride..end, offset);
                }
            }
            image = dest;
        }
        ScriptFilter::Clip { left, top, .. } => {
            let mut dest = new_buffer(w, h, bytes)?;
            copy_rows(&image, &mut dest, (left, top), (0, 0), (w, h));
            image = dest;
        }
        ScriptFilter::Mosaic { size } => {
            let step = size.clamp(1, w.max(h));
            for y in (0..h).step_by(step as usize) {
                for x in (0..w).step_by(step as usize) {
                    let right = (x + step).min(w);
                    let bottom = (y + step).min(h);
                    let count = u64::from((right - x) * (bottom - y));
                    let mut sum = [0u64; 4];
                    let row = |j| ((j * w + x) * 4) as usize..((j * w + right) * 4) as usize;
                    for j in y..bottom {
                        for pixel in image.data()[row(j)].as_chunks::<4>().0 {
                            for c in 0..4 {
                                sum[c] += u64::from(pixel[c]);
                            }
                        }
                    }
                    let average = sum.map(|v| ((v + count / 2) / count) as u8);
                    for j in y..bottom {
                        image.data_mut()[row(j)]
                            .as_chunks_mut::<4>()
                            .0
                            .fill(average);
                    }
                }
            }
        }
        ScriptFilter::BorderBlur {
            radius,
            aspect,
            alpha,
        } => {
            let (rx, ry) = ScriptFilter::border_radii(radius, aspect, w, h);
            let pixels = image.data_mut().as_chunks_mut::<4>().0;
            if alpha {
                feather_alpha(pixels, w as usize, rx as usize, ry as usize);
            } else {
                feather_rectangle(pixels, w as usize, rx as usize, ry as usize);
            }
        }
        ScriptFilter::Blur { radius: 0, .. } => (),
        ScriptFilter::Blur {
            radius,
            aspect,
            fixed,
            glow,
        } => {
            let (rx, ry) = ScriptFilter::blur_radii(radius, aspect);
            let mut dest = new_buffer(w, h, bytes)?;
            let offset = if fixed { (0, 0) } else { (rx, ry) };
            copy_rows(
                &image,
                &mut dest,
                (0, 0),
                offset,
                (image.width(), image.height()),
            );
            blur(&mut dest, [rx, ry], fixed, glow);
            image = dest;
        }
    }
    Ok(Some(image))
}

fn alpha12(p: &[u8; 4]) -> u32 {
    (u32::from(p[3]) * 4096 + 127) / 255
}

fn straight_yc([r, g, b, a]: [u8; 4]) -> ScriptYc {
    if a == 0 {
        return [0; 4];
    }
    let alpha = u32::from(a);
    let [r, g, b] = [r, g, b].map(|v| ((u32::from(v) * 255 + alpha / 2) / alpha) as u8);
    ScriptPixel::Rgba([r, g, b, a]).yc()
}

fn weighted_yc([y, cb, cr, a]: ScriptYc) -> ScriptYc {
    let [y, cb, cr] = [y, cb, cr].map(|v| ((i32::from(v) * i32::from(a)) >> 12) as i16);
    [y, cb, cr, a]
}

fn premultiplied_yc(yc: ScriptYc) -> [u8; 4] {
    let [r, g, b, a] = ScriptPixel::Yc(yc).rgba();
    let [r, g, b] = [r, g, b].map(|v| ((u32::from(v) * u32::from(a) + 127) / 255) as u8);
    [r, g, b, a]
}

fn replace_color(p: &mut [u8; 4], yc: ScriptYc) {
    let alpha = u32::from(p[3]);
    let rgba = ScriptPixel::Yc(yc).rgba();
    for c in 0..3 {
        p[c] = ((u32::from(rgba[c]) * alpha + 127) / 255) as u8;
    }
}

/// Apply gain and saturation after *each* axis, then composite the original
/// over the coloured coverage. Only the vertical running sums need storage.
fn border(image: &Pixmap, dest: &mut Pixmap, blur: u32, color: u32) {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let width = dest.width() as usize;
    let radius = (width - w) / 2;
    let kernel = 2 * radius + 1;
    let gain =
        (1024.0 / (1.0 + (2 * radius) as f64 * f64::from(blur.min(100)) / 100.0)).round() as u32;
    let coverage = |sum: u32| ((sum * gain) >> 10).min(4096);
    let [_, r, g, b] = color.to_be_bytes();
    let tint = [r, g, b, 255].map(u32::from);
    let src = image.data().as_chunks::<4>().0;
    let mut columns = vec![0_u32; w];
    for (y, row) in dest
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .chunks_exact_mut(width)
        .enumerate()
    {
        for (x, sum) in columns.iter_mut().enumerate() {
            if y >= kernel {
                *sum -= alpha12(&src[(y - kernel) * w + x]);
            }
            if y < h {
                *sum += alpha12(&src[y * w + x]);
            }
        }
        let mut sum = 0;
        for (x, p) in row.iter_mut().enumerate() {
            if x >= kernel {
                sum -= coverage(columns[x - kernel]);
            }
            if x < w {
                sum += coverage(columns[x]);
            }
            if (radius..w + radius).contains(&x) && (radius..h + radius).contains(&y) {
                *p = src[(y - radius) * w + (x - radius)];
            }
            let behind = coverage(sum) * (255 - u32::from(p[3]));
            for (channel, value) in p.iter_mut().zip(tint) {
                *channel += ((value * behind + 2048 * 255) / (4096 * 255)) as u8;
            }
        }
    }
}

/// These filters only remove coverage. Keep the straight colour of the source.
fn reduce_alpha(p: &mut [u8; 4], coverage: u32) {
    let old = u32::from(p[3]);
    let new = (coverage * 255 + 2048) >> 12;
    if new < old {
        *p = p.map(|c| ((u32::from(c) * new + old / 2) / old) as u8);
    }
}

fn feather_rectangle(pixels: &mut [[u8; 4]], w: usize, rx: usize, ry: usize) {
    // ExEdit tabulates a half cosine in 12-bit steps. Combine the horizontal
    // and vertical losses as a distance, not a product of two opacities.
    let loss = |r: usize, d: usize| {
        if d >= r {
            return 0;
        }
        let phase = 4096 - (r + 1 + d) * 4096 / (2 * r + 1);
        let angle = phase as f64 * std::f64::consts::PI / 4096.0;
        (2048.0 * (1.0 - angle.cos())) as u32
    };
    let horizontal: Vec<_> = (0..rx).map(|x| loss(rx, x)).collect();
    let h = pixels.len() / w;
    for (y, row) in pixels.chunks_exact_mut(w).enumerate() {
        let dy = loss(ry, y.min(h - 1 - y));
        for (x, p) in row.iter_mut().enumerate() {
            let dx = horizontal.get(x.min(w - 1 - x)).copied().unwrap_or(0);
            if dx != 0 || dy != 0 {
                let fade = 2 * (dx * dx + dy * dy).isqrt();
                reduce_alpha(p, alpha12(p).saturating_sub(fade));
            }
        }
    }
}

fn feather_alpha(pixels: &mut [[u8; 4]], w: usize, rx: usize, ry: usize) {
    // A separable box average with zero coverage outside the object. Sliding
    // sums keep both passes linear even at the 2000-pixel radius limit.
    let h = pixels.len() / w;
    let mut vertical = vec![0_u16; pixels.len()];
    for x in 0..w {
        let at = |y: usize| alpha12(&pixels[y * w + x]);
        let mut sum: u32 = (0..ry).map(at).sum();
        for y in 0..h {
            if y + ry < h {
                sum += at(y + ry);
            }
            if y > ry {
                sum -= at(y - ry - 1);
            }
            vertical[y * w + x] = (sum / (2 * ry + 1) as u32) as u16;
        }
    }
    for (row, values) in pixels.chunks_exact_mut(w).zip(vertical.chunks_exact(w)) {
        let mut sum: u32 = values[..rx].iter().copied().map(u32::from).sum();
        for (x, p) in row.iter_mut().enumerate() {
            if x + rx < w {
                sum += u32::from(values[x + rx]);
            }
            if x > rx {
                sum -= u32::from(values[x - rx - 1]);
            }
            let average = sum / (2 * rx + 1) as u32;
            let a = alpha12(p);
            let factor = ((average * a) >> 11).saturating_sub(4096);
            reduce_alpha(p, (a * factor) >> 12);
        }
    }
}

fn resize_smooth(
    image: Pixmap,
    w: u32,
    h: u32,
    available: usize,
    work: &mut usize,
) -> Result<Pixmap, ScriptRasterError> {
    let (sw, sh) = (image.width(), image.height());
    if (w, h) == (sw, sh) {
        return Ok(image);
    }
    // Triangle resampling uses a vertical float pass before the horizontal one.
    let extra = w as usize * h as usize * 4 + sw as usize * h as usize * size_of::<[f32; 4]>();
    if image.data().len() + extra > available {
        return Err(ScriptRasterError::BufferBudget);
    }
    *work = work
        .checked_sub(extra)
        .ok_or(ScriptRasterError::BufferBudget)?;
    let src = image::RgbaImage::from_raw(sw, sh, image.take())
        .ok_or(ScriptRasterError::InvalidDimensions)?;
    let dest = image::imageops::resize(&src, w, h, image::imageops::FilterType::Triangle);
    let size = tiny_skia::IntSize::from_wh(w, h).ok_or(ScriptRasterError::InvalidDimensions)?;
    Pixmap::from_vec(dest.into_raw(), size).ok_or(ScriptRasterError::AllocationFailed)
}

fn mirror(
    source: &Pixmap,
    dest: &mut Pixmap,
    direction: u8,
    transparency: u32,
    fade: u32,
    screen: (u32, u32),
) {
    let vertical = direction < 2;
    let leading = direction.is_multiple_of(2);
    let (size, total, extent, scene) = if vertical {
        (source.height(), dest.height(), source.width(), screen.1)
    } else {
        (source.width(), dest.width(), source.height(), screen.0)
    };
    let src = source.data().as_chunks::<4>().0;
    let dst = dest.data_mut().as_chunks_mut::<4>().0;
    // ExEdit normalizes the alpha slope to the scene axis, not the object
    // size. Distance zero is the first reflected pixel next to the seam.
    let opacity = 4096 - transparency.min(1000) * 4096 / 1000;
    let step = (fade.min(5000) * 4096 / 1000) * 4096 / scene.max(1);
    let half = total / 2;
    let index = |axis, cross, len| {
        if vertical {
            axis * extent + cross
        } else {
            cross * len + axis
        }
    };
    // Measure from the outer edge. A negative boundary crops the inside;
    // a positive one leaves a transparent gap on both sides of the seam.
    for i in 0..size.min(half) {
        let from = if leading { size - 1 - i } else { i };
        let to = if leading { total - 1 - i } else { i };
        let reflected = total - 1 - to;
        let loss = (u64::from(step) * u64::from(half - 1 - i)) >> 12;
        let alpha = opacity.saturating_sub(loss as u32);
        for j in 0..extent {
            let pixel = src[index(from, j, size) as usize];
            dst[index(to, j, total) as usize] = pixel;
            dst[index(reflected, j, total) as usize] =
                pixel.map(|v| ((u32::from(v) * alpha + 2048) >> 12) as u8);
        }
    }
}

fn correct_color(image: &mut Pixmap, [offset, y_scale, c_scale, hue, saturate]: [f32; 5]) {
    if [offset, y_scale, c_scale, hue] == [0.0, 256.0, 256.0, 0.0] {
        return;
    }
    const TURN: f32 = 65536.0 / std::f32::consts::TAU;
    for p in image.data_mut().as_chunks_mut::<4>().0 {
        let alpha = f32::from(p[3]);
        if alpha == 0.0 {
            continue;
        }
        let [r, g, b] = [p[0], p[1], p[2]].map(|v| f32::from(v) / alpha);
        let y = 0.299 * r + 0.587 * g + 0.114 * b;
        let mut cb = ((b - y) * (4096.0 / 1.772)).round();
        let mut cr = ((r - y) * (4096.0 / 1.402)).round();
        if hue != 0.0 {
            let radius = cb.abs().max(cr.abs());
            let phase = (cr.atan2(cb) * TURN).trunc() + hue;
            let (s, c) = (phase / TURN).sin_cos();
            cb = (radius * c).trunc();
            cr = (radius * s).trunc();
        }
        let mut light = ((y * 4096.0).round() * y_scale / 256.0).floor() + offset;
        cb = (cb * c_scale / 256.0).floor();
        cr = (cr * c_scale / 256.0).floor();
        if saturate != 0.0 {
            let roll = (1.0 + light / 1024.0)
                .min(3.0 - light / 4096.0)
                .clamp(0.0, 1.0);
            cb = (cb * roll).floor();
            cr = (cr * roll).floor();
            light = light.clamp(0.0, 8192.0);
        }
        let delta = [1.402 * cr, -0.344136 * cb - 0.714136 * cr, 1.772 * cb];
        for (channel, d) in p.iter_mut().zip(delta) {
            *channel = (((light + d) / 4096.0).clamp(0.0, 1.0) * alpha).round() as u8;
        }
    }
}

fn gradient(image: &mut Pixmap, g: freya_nle_core::exo::ScriptGradient) {
    let [start, end] = g.stops();
    let [nx, ny] = ScriptFilter::clip_normal(g.angle);
    let w = image.width() as usize;
    let x0 = 0.5 - w as f32 * 0.5 - g.center[0];
    let y0 = 0.5 - image.height() as f32 * 0.5 - g.center[1];
    for (y, row) in image.data_mut().chunks_exact_mut(4 * w).enumerate() {
        let dy = y0 + y as f32;
        for (x, p) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if p[3] == 0 {
                continue;
            }
            let dx = x0 + x as f32;
            let d = if g.radial {
                dx.hypot(dy)
            } else {
                -(dx * nx + dy * ny)
            };
            let t = if g.width == 0.0 {
                f32::from(d >= 0.0)
            } else {
                (d / g.width + if g.radial { 0.0 } else { 0.5 }).clamp(0.0, 1.0)
            };
            let tint = |i: usize| start[i] + (end[i] - start[i]) * t;
            let strength = tint(3);
            let alpha = f32::from(p[3]);
            let light_delta = if matches!(g.blend, 8 | 9) {
                let delta = |i: usize| tint(i) - f32::from(p[i]) / alpha;
                0.299 * delta(0) + 0.587 * delta(1) + 0.114 * delta(2)
            } else {
                0.0
            };
            for (i, channel) in p[..3].iter_mut().enumerate() {
                let base = f32::from(*channel) / alpha;
                let color = tint(i);
                let blended = match g.blend {
                    1 => base + color,
                    2 => base - color,
                    3 => base * color,
                    4 => 1.0 - (1.0 - base) * (1.0 - color),
                    5 if base < 0.5 => 2.0 * base * color,
                    5 => 1.0 - 2.0 * (1.0 - base) * (1.0 - color),
                    6 => base.max(color),
                    7 => base.min(color),
                    8 => base + light_delta,
                    9 => color - light_delta,
                    // Linear light can exceed reference white before the
                    // gradient strength mixes it back into the base.
                    10 => (base + color - 1.0).max(0.0),
                    11 => (base + 2.0 * color - 1.0).clamp(0.0, 2.0),
                    12 => (base - color).abs(),
                    _ => color,
                };
                *channel =
                    ((base + (blended - base) * strength).clamp(0.0, 1.0) * alpha).round() as u8;
            }
        }
    }
}

fn copy_rows(
    src: &Pixmap,
    dst: &mut Pixmap,
    (sx, sy): (u32, u32),
    (dx, dy): (u32, u32),
    (w, h): (u32, u32),
) {
    let len = w as usize * 4;
    for y in 0..h {
        let from = (((sy + y) * src.width() + sx) * 4) as usize;
        let to = (((dy + y) * dst.width() + dx) * 4) as usize;
        dst.data_mut()[to..to + len].copy_from_slice(&src.data()[from..from + len]);
    }
}

/// Alpha-weighted colour in float scratch space keeps faint halos alive across
/// all four passes. Only luma is averaged in the exponential domain.
fn blur(image: &mut Pixmap, radii: [u32; 2], fixed: bool, glow: u32) {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let k = crate::effects::blur_exponent(glow);
    let mut pixels = image
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| {
            let [r, g, b, a] = p.map(f32::from);
            if k == 0.0 || a == 0.0 {
                return [r, g, b, a];
            }
            let y = 0.299 * r + 0.587 * g + 0.114 * b;
            let chroma = |d: f32| (d / a * 256.0).round().clamp(-128.0, 127.0) * a / 256.0;
            [
                (k * y / a).exp() * a,
                chroma((b - y) / 1.772),
                chroma((r - y) / 1.402),
                a,
            ]
        })
        .collect::<Vec<_>>();
    let mut line = vec![[0.0; 4]; w.max(h)];
    for (radius, vertical) in crate::effects::blur_passes(radii) {
        let r = radius as usize;
        let (lines, len, stride, step) = if vertical { (w, h, w, 1) } else { (h, w, 1, w) };
        for j in 0..lines {
            let at = |i: usize| j * step + i * stride;
            for (i, p) in line[..len].iter_mut().enumerate() {
                *p = pixels[at(i)];
            }
            let mut sum = [0.0_f64; 4];
            let mut end = 0;
            for i in 0..len {
                let start = i.saturating_sub(r);
                while end < (i + r + 1).min(len) {
                    for (s, v) in sum.iter_mut().zip(line[end]) {
                        *s += f64::from(v);
                    }
                    end += 1;
                }
                if start > 0 {
                    for (s, v) in sum.iter_mut().zip(line[start - 1]) {
                        *s -= f64::from(v);
                    }
                }
                let count = if fixed { end - start } else { 2 * r + 1 };
                pixels[at(i)] = sum.map(|v| (v / count as f64) as f32);
            }
        }
    }
    for (p, [x, cb, cr, a]) in image
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(pixels)
    {
        let rgb = if k > 0.0 && a > 0.0 {
            let y = (x / a).ln() * a / k;
            [
                y + 1.402 * cr,
                y - 0.344136 * cb - 0.714136 * cr,
                y + 1.772 * cb,
            ]
        } else {
            [x, cb, cr]
        };
        p[3] = a.round() as u8;
        for (c, value) in p.iter_mut().zip(rgb) {
            *c = value.min(a).round() as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_loop_wraps_signed_offsets_and_preserves_premultiplied_pixels() {
        let mut image = Pixmap::new(3, 2).unwrap();
        let pixels = [0, 1, 2, 3, 4, 5].map(|v| [v, 2 * v, 3 * v, 40 * v]);
        image.data_mut().copy_from_slice(pixels.as_flattened());
        for (offset, order) in [
            ([0, 0], [0, 1, 2, 3, 4, 5]),
            ([4, -3], [4, 5, 3, 1, 2, 0]),
            ([-4, 2], [2, 0, 1, 5, 3, 4]),
        ] {
            let filter = ScriptFilter::ImageLoop {
                count: [2, 3],
                offset,
            };
            let mut work = 144;
            assert!(matches!(
                apply(image.clone(), filter, (1, 1), 167, &mut work),
                Err(ScriptRasterError::BufferBudget)
            ));
            let dest = apply(image.clone(), filter, (1, 1), 168, &mut work)
                .unwrap()
                .unwrap();
            assert_eq!((dest.width(), dest.height(), work), (6, 6, 0));
            for (i, p) in dest.data().as_chunks::<4>().0.iter().enumerate() {
                assert_eq!(*p, pixels[order[(i / 6 % 2) * 3 + i % 3]]);
            }
        }
    }

    #[test]
    fn image_loop_shrinks_one_tile_before_allocating_the_grid() {
        let mut image = Pixmap::new(64, 4).unwrap();
        image.data_mut().as_chunks_mut::<4>().0[..128].fill([60, 90, 120, 150]);
        let filter = ScriptFilter::ImageLoop {
            count: [256, 1],
            offset: [0, 0],
        };
        let grid = 8192 * 2 * 4;
        let tile = 32 * 2 * 4;
        let mut work = grid + tile + 64 * 2 * 16;
        assert!(matches!(
            apply(image.clone(), filter, (1, 1), grid + tile, &mut (work - 1)),
            Err(ScriptRasterError::BufferBudget)
        ));
        let dest = apply(image, filter, (1, 1), grid + tile, &mut work)
            .unwrap()
            .unwrap();
        assert_eq!((dest.width(), dest.height(), work), (8192, 2, 0));
        let a = dest.pixel(0, 0).unwrap();
        let b = dest.pixel(0, 1).unwrap();
        assert!(a.alpha() < 150 && a.alpha() > b.alpha() && b.alpha() > 0);
        assert!(dest.pixels()[..8192].iter().all(|p| *p == a));
        assert!(dest.pixels()[8192..].iter().all(|p| *p == b));
    }

    #[test]
    fn mirror_crops_or_separates_the_halves_and_fades_only_the_reflection() {
        for direction in 0..4 {
            let vertical = direction < 2;
            let (w, h, screen) = if vertical {
                (2, 3, (13, 4))
            } else {
                (3, 2, (4, 13))
            };
            let mut image = Pixmap::new(w, h).unwrap();
            for (i, p) in image
                .data_mut()
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .enumerate()
            {
                let (x, y) = (i % w as usize, i / w as usize);
                let (axis, cross) = if vertical { (y, x) } else { (x, y) };
                *p = [40 * (axis as u8 + 1), 40 * cross as u8, 0, 160];
            }
            for boundary in [-1, 0, 1] {
                let filter = ScriptFilter::Mirror {
                    direction,
                    boundary,
                    transparency: 250,
                    fade: 1000,
                    move_center: false,
                };
                let half = (3 + boundary) as usize;
                let mut work = half * 16;
                assert!(matches!(
                    apply(image.clone(), filter, screen, 24 + half * 16 - 1, &mut work),
                    Err(ScriptRasterError::BufferBudget)
                ));
                let dest = apply(image.clone(), filter, screen, 24 + half * 16, &mut work)
                    .unwrap()
                    .unwrap();
                assert_eq!(work, 0);
                let row = |cross: usize| -> Vec<_> {
                    (0..2 * half)
                        .map(|axis| {
                            let index = if vertical {
                                axis * 2 + cross
                            } else {
                                cross * 2 * half + axis
                            };
                            dest.data().as_chunks::<4>().0[index]
                        })
                        .collect()
                };
                let reds: &[u8] = match (direction.is_multiple_of(2), boundary) {
                    (false, -1) => &[40, 80, 60, 20],
                    (false, 0) => &[40, 80, 120, 90, 40, 10],
                    (false, _) => &[40, 80, 120, 0, 0, 60, 20, 0],
                    (true, -1) => &[60, 60, 80, 120],
                    (true, 0) => &[30, 40, 30, 40, 80, 120],
                    (true, _) => &[0, 20, 20, 0, 0, 40, 80, 120],
                };
                assert_eq!(row(0).iter().map(|p| p[0]).collect::<Vec<_>>(), reds);
                for (a, b) in row(0).into_iter().zip(row(1)) {
                    assert_eq!(a, [b[0], 0, 0, b[3]]);
                    assert_eq!(b[1] * 4, b[3]);
                }
            }
        }
    }

    #[test]
    fn quarter_turns_permute_whole_pixels_and_only_allocate_for_swapped_axes() {
        let mut image = Pixmap::new(3, 2).unwrap();
        let pixels = [0, 1, 2, 3, 4, 5].map(|v| [v, 2 * v, 3 * v, 40 * v]);
        image.data_mut().copy_from_slice(pixels.as_flattened());
        for (turns, order, size, live) in [
            (1, [3, 0, 4, 1, 5, 2], (2, 3), 48),
            (2, [5, 4, 3, 2, 1, 0], (3, 2), 24),
            (3, [2, 5, 1, 4, 0, 3], (2, 3), 48),
        ] {
            let filter = ScriptFilter::QuarterTurns(turns);
            let mut work = 24;
            assert!(matches!(
                apply(image.clone(), filter, (3, 2), live - 1, &mut work),
                Err(ScriptRasterError::BufferBudget)
            ));
            let result = apply(image.clone(), filter, (3, 2), live, &mut work)
                .unwrap()
                .unwrap();
            assert_eq!(work, 0);
            assert_eq!((result.width(), result.height()), size);
            assert_eq!(result.data(), order.map(|i| pixels[i]).as_flattened());
        }
    }

    #[test]
    fn expansion_preserves_corners_alpha_and_buffer_limits() {
        let mut image = Pixmap::new(2, 2).unwrap();
        let pixels = [[80, 0, 0, 80], [0, 120, 0, 120], [0, 0, 150, 150], [0; 4]];
        image.data_mut().copy_from_slice(pixels.as_flattened());
        assert_eq!(ScriptFilter::expansion(8189, 2, 4), (2, 1));
        for fill in [false, true] {
            let filter = ScriptFilter::Expand {
                left: 2,
                top: 1,
                right: 1,
                bottom: 2,
                fill,
            };
            let mut work = 100;
            assert!(matches!(
                apply(image.clone(), filter, (2, 2), 115, &mut work),
                Err(ScriptRasterError::BufferBudget)
            ));
            let dest = apply(image.clone(), filter, (2, 2), 116, &mut work)
                .unwrap()
                .unwrap();
            assert_eq!(work, 0);
            for (i, &pixel) in dest.data().as_chunks::<4>().0.iter().enumerate() {
                let (x, y) = (i % 5, i / 5);
                let inside = (2..4).contains(&x) && (1..3).contains(&y);
                let expected = if fill || inside {
                    pixels[(y.clamp(1, 2) - 1) * 2 + x.clamp(2, 3) - 2]
                } else {
                    [0; 4]
                };
                assert_eq!(pixel, expected, "{x},{y} fill={fill}");
            }
        }
    }

    #[test]
    fn resize_nearest_samples_top_left_and_smooth_preserves_premultiplication() {
        let filter = |nearest, w: u32, h: u32| ScriptFilter::Resize {
            tracks: [10_000, w * 100, h * 100],
            pixels: true,
            nearest,
        };
        let mut image = Pixmap::new(3, 2).unwrap();
        for (i, p) in image
            .data_mut()
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .enumerate()
        {
            *p = [i as u8, 0, 0, 255];
        }
        let mut work = 8;
        let result = apply(image, filter(true, 2, 1), (3, 2), 32, &mut work)
            .unwrap()
            .unwrap();
        assert_eq!(result.data(), &[0, 0, 0, 255, 1, 0, 0, 255]);
        assert_eq!(work, 0);
        let mut edge = Pixmap::new(2, 1).unwrap();
        edge.data_mut()[..4].copy_from_slice(&[255, 0, 0, 255]);
        let smooth = filter(false, 1, 1);
        let mut work = 36;
        assert!(matches!(
            apply(edge.clone(), smooth, (2, 1), 43, &mut work),
            Err(ScriptRasterError::BufferBudget)
        ));
        let result = apply(edge, smooth, (2, 1), 44, &mut work).unwrap().unwrap();
        assert_eq!(result.data(), &[128, 0, 0, 128]);
        assert_eq!(work, 0);
    }

    #[test]
    fn border_saturates_vertical_coverage_before_the_horizontal_pass() {
        let mut image = Pixmap::new(1, 3).unwrap();
        image
            .data_mut()
            .as_chunks_mut::<4>()
            .0
            .fill([0, 0, 255, 255]);
        let filter = ScriptFilter::Border {
            radius: 1,
            blur: 50,
            color: 0xff0000,
        };
        let mut work = 3 * 5 * 4 + 4;
        assert!(matches!(
            apply(image.clone(), filter, (1, 1), 75, &mut work),
            Err(ScriptRasterError::BufferBudget)
        ));
        let dest = apply(image, filter, (1, 1), 76, &mut work)
            .unwrap()
            .unwrap();
        assert_eq!((dest.width(), dest.height(), work), (3, 5, 0));
        let p = dest.data().as_chunks::<4>().0;
        assert_eq!(p[0], [64, 0, 0, 64]);
        assert_eq!(p[6], [128, 0, 0, 128]);
        assert_eq!(p[7], [0, 0, 255, 255]);
        assert_eq!(p[14], p[0]);
    }

    #[test]
    fn border_places_the_original_over_a_translucent_outline() {
        let mut image = Pixmap::new(1, 1).unwrap();
        image.data_mut().copy_from_slice(&[0, 128, 0, 128]);
        let filter = ScriptFilter::Border {
            radius: 2,
            blur: 0,
            color: 0x8000ff,
        };
        let dest = apply(image, filter, (1, 1), 108, &mut 104)
            .unwrap()
            .unwrap();
        for (i, p) in dest.data().as_chunks::<4>().0.iter().enumerate() {
            assert_eq!(
                *p,
                if i == 12 {
                    [32, 128, 64, 192]
                } else {
                    [64, 0, 128, 128]
                }
            );
        }
    }

    #[test]
    fn border_blur_follows_the_rectangle_or_the_source_alpha_not_rgb() {
        let mut image = Pixmap::new(7, 7).unwrap();
        let pixels = image.data_mut().as_chunks_mut::<4>().0;
        pixels.fill([255, 0, 0, 255]);
        pixels[24] = [0; 4];
        pixels[0] = [128, 0, 0, 128];
        let render = |alpha, aspect| {
            let filter = ScriptFilter::BorderBlur {
                radius: 2,
                aspect,
                alpha,
            };
            let bytes = 7 * 7 * 4;
            let limit = bytes
                + if alpha {
                    7 * 7 * 2
                } else if aspect == -1000 {
                    0
                } else {
                    8
                };
            let mut work = bytes;
            assert!(matches!(
                apply(image.clone(), filter, (7, 7), limit - 1, &mut work),
                Err(ScriptRasterError::BufferBudget)
            ));
            let out = apply(image.clone(), filter, (7, 7), limit, &mut work)
                .unwrap()
                .unwrap();
            assert_eq!(work, 0);
            out.data()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&p| {
                    assert_eq!(p, [p[3], 0, 0, p[3]]);
                    p[3]
                })
                .collect::<Vec<_>>()
        };
        let edge = render(false, 0);
        assert_eq!(edge[0], 0);
        assert_eq!(edge[6], 6);
        assert_eq!(edge[8], 186);
        assert_eq!(&edge[21..28], &[79, 206, 255, 0, 255, 206, 79]);
        let vertical = render(false, -1000);
        assert_eq!(&vertical[21..28], &[255, 255, 255, 0, 255, 255, 255]);
        assert_eq!(&vertical[0..3], &[0, 79, 79]);
        let contour = render(true, 0);
        assert_eq!(contour[6], 0);
        // The two integer divisions give 3112/4096 at x=1; applying the
        // contrast step before conversion to 8-bit gives 132.48, not 132.6.
        assert_eq!(&contour[21..28], &[51, 132, 235, 0, 235, 132, 51]);
        let horizontal = render(true, 1000);
        assert_eq!(&horizontal[21..28], &[51, 51, 153, 0, 153, 51, 51]);
        assert_eq!(horizontal[3], 255);
    }

    #[test]
    fn monochrome_mixes_chroma_with_or_without_the_luma_delta() {
        let render = |preserve_luma, strength| {
            let mut image = Pixmap::new(3, 1).unwrap();
            image.data_mut()[..8].copy_from_slice(&[128, 128, 128, 255, 64, 64, 64, 128]);
            let filter = ScriptFilter::Monochrome {
                color: 0x806040,
                strength,
                preserve_luma,
            };
            let mut work = 12;
            apply(image, filter, (3, 1), 12, &mut work)
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            render(false, 1.0).data(),
            &[128, 96, 64, 255, 64, 48, 32, 128, 0, 0, 0, 0]
        );
        // Target Y is 101.92, so preserving input Y adds 26.08 to each channel.
        assert_eq!(
            render(true, 1.0).data(),
            &[154, 122, 90, 255, 77, 61, 45, 128, 0, 0, 0, 0]
        );
        assert_eq!(&render(true, 0.5).data()[..4], &[141, 125, 109, 255]);
    }

    #[test]
    fn classic_blur_splits_the_radius_and_only_exponentiates_luma() {
        let render = |radius, glow, fixed| {
            let mut image = Pixmap::new(5, 1).unwrap();
            image.data_mut().fill(255);
            for (i, p) in image
                .data_mut()
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .enumerate()
            {
                if i != 2 {
                    p[..3].fill(0);
                }
            }
            let filter = ScriptFilter::Blur {
                radius,
                aspect: 1000,
                glow,
                fixed,
            };
            let mut budget = usize::MAX;
            apply(image, filter, (5, 1), usize::MAX, &mut budget)
                .unwrap()
                .unwrap()
        };
        let linear = render(2, 0, true);
        assert_eq!(
            linear
                .data()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[0])
                .collect::<Vec<_>>(),
            [43, 57, 85, 57, 43]
        );
        let glow = render(2, 60, true);
        // ln((1.06^256+2)/3) / (256*ln(1.06)) = 0.9263...
        assert_eq!(&glow.data()[8..12], &[236, 236, 236, 255]);
        let expanded = render(2, 60, false);
        assert_eq!((expanded.width(), expanded.height()), (9, 1));
        assert_eq!(&expanded.data()[..4], &[0, 0, 0, 28]);
        assert_eq!(render(0, 60, true).data()[8], 255);
    }
}
