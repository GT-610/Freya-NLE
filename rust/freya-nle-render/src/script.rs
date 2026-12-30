//! CPU rasterization of ExEdit custom-object script draws.
//!
//! [`rasterize_script_object`] takes the draw list an evaluation of one frame produced
//! and composes it into a frame-sized texture with straight RGBA. Scripts draw in
//! ExEdit's screen space — coordinates are pixels from the screen centre, `obj.ox`
//! moves right and `obj.oy` moves down — so the canvas is the scene size and the
//! compositor's layer transform (the object's own placement) positions the result.
//!
//! Draws use figures, text, images, pixel snapshots or named buffers.
//! Blend modes map to tiny-skia's; ExEdit's 減算 has no
//! tiny-skia equivalent and uses `Difference` as the nearest mode. Text alignment 9 and
//! above is vertical writing, which the shared text rasterizer does not carry, so a draw
//! asking for it fails with [`ScriptRasterError::UnsupportedText`] and the caller keeps
//! its fallback rather than drawing a horizontal guess.

use freya_nle_core::api::ScriptRenderPlan;
use freya_nle_core::api::TextRenderPlan;
use freya_nle_core::exo::{
    ScriptAudio, ScriptBlend, ScriptBufferOp, ScriptBufferTransfer, ScriptDraw, ScriptDrawBudget,
    ScriptDrawError, ScriptDrawOutput, ScriptDrawTarget, ScriptFont, ScriptMovie, ScriptPixels,
    ScriptQuad, ScriptResource, ScriptTextMeasure, ScriptTransform,
};
use freya_nle_media::VideoFrame;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::f32::consts::PI;
use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tiny_skia::{
    BlendMode, FillRule, FilterQuality, Paint, PathBuilder, Pattern, Pixmap, Point, Rect,
    SpreadMode, Stroke, Transform,
};

use crate::pixels::straight_alpha_rgba;
use crate::text::TextRasterizer;

mod animation;
mod composite;
mod filters;
pub use animation::{rasterize_animation, rasterize_animation_with_frame};

const MAX_RASTER_DIMENSION: f32 = freya_nle_core::exo::MAX_SCRIPT_DIMENSION as f32;
/// One scene-sized canvas at 8K is already 256 MiB; refuse beyond that.
const MAX_CANVAS_PIXELS: u64 = 64 * 1024 * 1024;
/// Bytes every script buffer in one evaluation may retain together.
const MAX_BUFFER_BYTES: usize = 512 * 1024 * 1024;
/// Sides the circle approximation uses, matching the object-file import's dense polygon.
const CIRCLE_SIDES: u32 = 64;
/// Star proportions match the native shape object's default.
const STAR_INNER_RADIUS_PERCENT: f64 = 45.0;
/// Corner rounding for `round` figures; ExEdit exposes no radius, so this is the
/// approximation the native rounded rectangle uses.
const ROUND_CORNER_FRACTION: f64 = 0.25;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptRasterError {
    InvalidDimensions,
    UnsupportedFigure(String),
    UnsupportedText,
    UnsupportedQuad,
    TextRaster(String),
    ImageDecode(String),
    FrameBuffer(String),
    AllocationFailed,
    /// The script's buffers together exceed the raster byte limit.
    BufferBudget,
}

impl Display for ScriptRasterError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidDimensions => {
                "script canvas dimensions are invalid or exceed the raster limit"
            }
            Self::UnsupportedFigure(name) => {
                return write!(formatter, "unsupported script figure: {name}");
            }
            // The quad's corners carry x, y and z (classic ExEdit copies twelve
            // coordinates into its object), and the projection for a non-zero
            // depth happens in AviUtl's frame-buffer draw, which receives the
            // object transform plus the four corners. Freya rasters only the
            // zero-depth case, so the message names the gap instead of implying
            // a malformed call.
            Self::UnsupportedQuad => {
                "obj.drawpoly face has depth: its projection lives in AviUtl's frame-buffer draw, so only zero-depth faces rasterize"
            },
            Self::UnsupportedText => "a script drew vertical text, which is not rasterized",
            Self::ImageDecode(path) => {
                return write!(formatter, "could not decode script image: {path}");
            }
            Self::FrameBuffer(reason) => return write!(formatter, "script frame buffer: {reason}"),
            Self::TextRaster(reason) => {
                return write!(formatter, "script text rasterization failed: {reason}");
            }
            Self::AllocationFailed => "the script canvas could not be allocated",
            Self::BufferBudget => "script buffers exceed the raster byte limit",
        })
    }
}

impl Error for ScriptRasterError {}

/// One layer's scene prefix and direct screen writes. A pixel retry and the
/// final raster share one readback. Only the object gets a layer transform.
#[derive(Default)]
pub struct ScriptFrameBuffer<'a> {
    capture: Option<&'a mut dyn FnMut() -> Result<ScriptPixels, String>>,
    audio: Option<&'a mut dyn FnMut() -> Result<Arc<ScriptAudio>, String>>,
    pixels: Option<ScriptPixels>,
    overlay: Option<Arc<VideoFrame>>,
}

impl<'a> ScriptFrameBuffer<'a> {
    pub fn new(capture: &'a mut dyn FnMut() -> Result<ScriptPixels, String>) -> Self {
        Self {
            capture: Some(capture),
            ..Default::default()
        }
    }

    /// Only a real `getaudio` request should cause a timeline decode.
    pub fn with_audio(
        mut self,
        audio: &'a mut dyn FnMut() -> Result<Arc<ScriptAudio>, String>,
    ) -> Self {
        self.audio = Some(audio);
        self
    }

    pub fn captured(&self) -> bool {
        self.pixels.is_some()
    }

    /// Transparent where the script left the scene unchanged, opaque at
    /// written pixels. Compose before the object's own draws, in screen space.
    pub fn into_overlay(self) -> Option<Arc<VideoFrame>> {
        self.overlay
    }

    fn write(
        &mut self,
        canvas: &mut Pixmap,
        writes: &[(u32, [u8; 4])],
        budget: &mut BufferBudget,
    ) -> Result<(), ScriptRasterError> {
        let bytes = canvas.data().len();
        let allocate = self
            .overlay
            .as_ref()
            .is_none_or(|pixels| Arc::strong_count(pixels) > 1);
        let cost = std::mem::size_of_val(writes) + if allocate { bytes } else { 0 };
        budget.work_remaining = budget
            .work_remaining
            .checked_sub(cost)
            .ok_or(ScriptRasterError::BufferBudget)?;
        let overlay = self.overlay.get_or_insert_with(|| {
            Arc::new(VideoFrame {
                revision: freya_nle_media::next_frame_revision(),
                width: canvas.width(),
                height: canvas.height(),
                rgba: vec![0; bytes],
                timestamp_seconds: 0.0,
            })
        });
        if (overlay.width, overlay.height) != (canvas.width(), canvas.height()) {
            return Err(ScriptRasterError::InvalidDimensions);
        }
        let target = Arc::make_mut(overlay).rgba.as_chunks_mut::<4>().0;
        let foreground = canvas.data_mut().as_chunks_mut::<4>().0;
        for &(index, rgba) in writes {
            let i = index as usize;
            *target
                .get_mut(i)
                .ok_or(ScriptRasterError::InvalidDimensions)? = rgba;
            // This replacement already contains any preceding draw under it.
            foreground[i] = [0; 4];
        }
        Ok(())
    }

    fn resolve(&mut self, screen: (u32, u32)) -> Result<&[u8], ScriptRasterError> {
        if self.pixels.is_none() {
            let capture = self.capture.as_mut().ok_or_else(|| {
                ScriptRasterError::FrameBuffer("no scene composite was supplied".into())
            })?;
            self.pixels = Some(capture().map_err(ScriptRasterError::FrameBuffer)?);
        }
        let pixels = self.pixels.as_ref().unwrap();
        if (pixels.width, pixels.height) != (screen.0.into(), screen.1.into())
            || pixels.rgba.len() != (screen.0 * screen.1 * 4) as usize
        {
            return Err(ScriptRasterError::InvalidDimensions);
        }
        Ok(&pixels.rgba)
    }
}

/// A present slot with no pixels is a successful, fully cropped image. An
/// absent key still means that the requested buffer was never populated.
type ScriptBuffers = BTreeMap<Arc<str>, Option<Pixmap>>;

/// Renders one draw onto `canvas`, resolving buffer resources against `buffers`.
fn stamp_draw(
    canvas: &mut Pixmap,
    draw: &ScriptDraw,
    center: Point,
    text: &TextRasterizer,
    timestamp_seconds: f64,
    buffers: &ScriptBuffers,
    budget: &mut BufferBudget,
) -> Result<(), ScriptRasterError> {
    let mut stamp =
        |bounds: Rect, paint: &dyn Fn(&mut Pixmap, Point) -> Result<(), ScriptRasterError>| {
            if composite::needs_scratch(draw.blend) {
                let mut available = buffer_space(buffers, budget.live_limit);
                if draw.target == ScriptDrawTarget::Temp {
                    available = available.saturating_sub(canvas.data().len());
                }
                composite::stamp(
                    canvas,
                    draw,
                    center,
                    bounds,
                    (available, &mut budget.work_remaining),
                    paint,
                )
            } else {
                paint(canvas, center)
            }
        };
    let quad_bounds = if let Some(quad) = draw.quad {
        if quad.points.iter().any(|point| point[2] != 0.0) {
            return Err(ScriptRasterError::UnsupportedQuad);
        }
        let points = quad
            .points
            .map(|p| Point::from_xy(p[0] as f32, p[1] as f32));
        // A zero-area face covers no pixels. Classic's rasterizer simply leaves
        // them untouched, which is what a script that passed a table argument
        // to `obj.drawpoly` produces (every coordinate reads as zero).
        if quad_area(&points) == 0.0 {
            return Ok(());
        }
        // Classic documents a clockwise vertex order as the front face and
        // `obj.setoption("culling", 1)` as dropping the other one.
        if draw.culling && !front_face(&points) {
            return Ok(());
        }
        let bounds = Rect::from_points(&points).ok_or(ScriptRasterError::InvalidDimensions)?;
        // A plain rectangle supplies one constant colour across the entire
        // face. Fill it once, without an artificial diagonal or an intermediate
        // texture whose antialiased border would stretch across the polygon.
        let solid = match &draw.resource {
            Some(ScriptResource::Background { color, line: 0, .. }) => Some(*color),
            Some(ScriptResource::Figure {
                name,
                color,
                size,
                line: 0.0,
                round: false,
                aspect,
            }) if figure_kind(name) == Some(FigureKind::Rectangle)
                && *size > 0.0
                && aspect.abs() < 1.0 =>
            {
                Some(color.unwrap_or(0xffffff))
            }
            _ => None,
        };
        if let Some(color) = solid
            && quad.uv.is_none()
        {
            if !convex(&points) {
                return Err(ScriptRasterError::UnsupportedQuad);
            }
            let path = quad_path(&points)?;
            let mut paint = Paint {
                anti_alias: draw.antialias,
                blend_mode: blend_mode(draw.blend),
                ..Paint::default()
            };
            paint.set_color(figure_color(Some(color), draw.transform.alpha as f32));
            return stamp(bounds, &|canvas, center| {
                canvas.fill_path(
                    &path,
                    &paint,
                    FillRule::Winding,
                    draw_transform(draw, center),
                    None,
                );
                Ok(())
            });
        }
        // A single affine pattern must agree at all four corners. Reject a
        // distorted destination or UV rectangle instead of ignoring corner 2.
        let parallelogram = |a: f64, b: f64, c: f64, d: f64| {
            let scale = a.abs().max(b.abs()).max(c.abs()).max(d.abs()).max(1.0);
            (a + c - b - d).abs() <= scale * 1e-9
        };
        for axis in 0..2 {
            let [a, b, c, d] = quad.points.map(|point| point[axis]);
            if !parallelogram(a, b, c, d)
                || quad.uv.is_some_and(|uv| {
                    !parallelogram(uv[axis], uv[2 + axis], uv[4 + axis], uv[6 + axis])
                })
            {
                return Err(ScriptRasterError::UnsupportedQuad);
            }
        }
        Some(bounds)
    } else {
        None
    };
    let mut texture = |source: &Pixmap| {
        let bounds = if let Some(bounds) = quad_bounds {
            bounds
        } else {
            let (w, h) = (source.width() as f32, source.height() as f32);
            let (x, y) = texture_origin(draw, w, h);
            Rect::from_xywh(x, y, w, h).ok_or(ScriptRasterError::InvalidDimensions)?
        };
        stamp(bounds, &|canvas, center| {
            stamp_pixmap(canvas, draw, center, source, draw.quad)
        })
    };
    match &draw.resource {
        Some(ScriptResource::Background {
            width,
            height,
            color,
            line,
        }) if draw.quad.is_none() => {
            let bounds = background_bounds(*width, *height)?;
            let mut paint = Paint {
                anti_alias: draw.antialias,
                blend_mode: blend_mode(draw.blend),
                ..Paint::default()
            };
            paint.set_color(figure_color(Some(*color), draw.transform.alpha as f32));
            stamp(bounds, &|canvas, center| {
                paint_background(canvas, bounds, *line, &paint, draw_transform(draw, center));
                Ok(())
            })?;
        }
        Some(ScriptResource::Figure { size, line, .. }) if draw.quad.is_none() => {
            let r = (size.max(0.0) + line.max(0.0) * 0.5) as f32;
            if let Some(bounds) = Rect::from_ltrb(-r, -r, r, r) {
                stamp(bounds, &|canvas, center| draw_figure(canvas, draw, center))?;
            }
        }
        Some(ScriptResource::Buffer { name }) => {
            if let Some(Some(source)) = buffers.get(name) {
                texture(source)?;
            }
        }
        Some(resource) => {
            if let Some(source) = resource_pixmap(
                resource,
                text,
                timestamp_seconds,
                &draw.font,
                MAX_BUFFER_BYTES,
            )? {
                texture(&source)?;
            }
        }
        None => (),
    }
    Ok(())
}

/// A replacement frees live space, but never refunds transfer or rasterization work.
struct BufferBudget {
    live_limit: usize,
    work_remaining: usize,
}

impl BufferBudget {
    fn snapshot(&mut self, source: &Pixmap, available: usize) -> Result<Pixmap, ScriptRasterError> {
        let bytes = source.data().len();
        if bytes > available || bytes > self.work_remaining {
            return Err(ScriptRasterError::BufferBudget);
        }
        self.work_remaining -= bytes;
        Ok(source.clone())
    }
}

/// Applies one buffer transfer: the named buffer takes the source content. An object
/// source renders into a buffer sized to the resource; a buffer source copies it.
fn apply_buffer_transfer(
    buffers: &mut ScriptBuffers,
    op: &ScriptBufferOp,
    budget: &mut BufferBudget,
    screen: (u32, u32),
    text: &TextRasterizer,
    timestamp_seconds: f64,
    frame: (&mut Pixmap, &mut ScriptFrameBuffer<'_>),
) -> Result<(), ScriptRasterError> {
    let (destination, resource) = match &op.transfer {
        ScriptBufferTransfer::WriteFrame(writes) => {
            return frame.1.write(frame.0, writes, budget);
        }
        ScriptBufferTransfer::ClearTemp { width, height } => {
            buffers.remove("tmp");
            let available = buffer_space(buffers, budget.live_limit).min(budget.work_remaining);
            let image = new_buffer(*width, *height, available)?;
            budget.work_remaining -= image.data().len();
            buffers.insert("tmp".into(), Some(image));
            return Ok(());
        }
        ScriptBufferTransfer::CaptureFrame {
            destination,
            x,
            y,
            width,
            height,
        } => {
            if *width == 0
                || *height == 0
                || *width > screen.0
                || *height > screen.1
                || *x > screen.0 - width
                || *y > screen.1 - height
            {
                return Err(ScriptRasterError::InvalidDimensions);
            }
            buffers.remove(destination);
            let available = buffer_space(buffers, budget.live_limit).min(budget.work_remaining);
            let mut image = new_buffer(*width, *height, available)?;
            budget.work_remaining -= image.data().len();
            let (canvas, backdrop) = frame;
            let overlay = backdrop.overlay.clone();
            let overlay = overlay.as_ref().map(|image| image.rgba.as_chunks::<4>().0);
            let source = backdrop.resolve(screen)?;
            // Only the requested rectangle is copied. The in-script canvas is
            // premultiplied, and the composited frame has no alpha channel.
            let stride = *width as usize * 4;
            for (row, dst) in image.data_mut().chunks_exact_mut(stride).enumerate() {
                let start = ((row + *y as usize) * screen.0 as usize + *x as usize) * 4;
                let region = start..start + stride;
                let under = source[region.clone()].as_chunks::<4>().0;
                let over = canvas.data()[region].as_chunks::<4>().0;
                for (i, ((out, bg), fg)) in dst
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(under)
                    .zip(over)
                    .enumerate()
                {
                    let bg = overlay
                        .and_then(|pixels| pixels.get(start / 4 + i))
                        .filter(|p| p[3] != 0)
                        .unwrap_or(bg);
                    let weight = 255 - u16::from(fg[3]);
                    for c in 0..3 {
                        out[c] =
                            fg[c].saturating_add(((u16::from(bg[c]) * weight + 127) / 255) as u8);
                    }
                    out[3] = 255;
                }
            }
            buffers.insert(destination.clone(), Some(image));
            return Ok(());
        }
        ScriptBufferTransfer::LoadTempRegion {
            x,
            y,
            width,
            height,
        } => {
            buffers.remove("obj");
            let Some(Some(source)) = buffers.get("tmp") else {
                return Ok(());
            };
            if *width > source.width()
                || *height > source.height()
                || *x > source.width() - width
                || *y > source.height() - height
            {
                return Ok(());
            }
            let available = buffer_space(buffers, budget.live_limit).min(budget.work_remaining);
            let mut image = new_buffer(*width, *height, available)?;
            budget.work_remaining -= image.data().len();
            for (row, dst) in image
                .data_mut()
                .chunks_exact_mut(*width as usize * 4)
                .enumerate()
            {
                let start = ((row + *y as usize) * source.width() as usize + *x as usize) * 4;
                dst.copy_from_slice(&source.data()[start..start + dst.len()]);
            }
            buffers.insert("obj".into(), Some(image));
            return Ok(());
        }
        ScriptBufferTransfer::BufferFromResource {
            destination,
            resource,
        } => (destination, resource),
        ScriptBufferTransfer::ProjectObject(transform) => {
            let Some(source) = buffers.get("obj").and_then(Option::as_ref) else {
                return Ok(());
            };
            if *transform == ScriptTransform::default()
                && (source.width(), source.height()) == screen
            {
                return Ok(());
            }
            let available = buffer_space(buffers, budget.live_limit).min(budget.work_remaining);
            let mut dest = new_buffer(screen.0, screen.1, available)?;
            budget.work_remaining -= dest.data().len();
            // Project into the private object, never onto earlier frame draws.
            let draw = ScriptDraw {
                after_effect: 0,
                transform: *transform,
                font: ScriptFont::default(),
                resource: None,
                quad: None,
                blend: ScriptBlend::Normal,
                target: ScriptDrawTarget::Frame,
                antialias: true,
                culling: false,
            };
            let center = Point::from_xy(screen.0 as f32 / 2.0, screen.1 as f32 / 2.0);
            stamp_pixmap(&mut dest, &draw, center, source, None)?;
            buffers.insert("obj".into(), Some(dest));
            return Ok(());
        }
        ScriptBufferTransfer::FilterObject(filter) => {
            let Some(image) = buffers.get_mut("obj").and_then(Option::take) else {
                return Ok(());
            };
            let available = buffer_space(buffers, budget.live_limit);
            let result = filters::apply(
                image,
                *filter,
                screen,
                available,
                &mut budget.work_remaining,
            )?;
            buffers.insert("obj".into(), result);
            return Ok(());
        }
    };
    if matches!(resource, Some(ScriptResource::Buffer { name }) if name == destination) {
        return Ok(());
    }
    // Release the old image before allocating its replacement, including when
    // the replacement is a copy of a different named buffer.
    let previous_size = buffers
        .remove(destination)
        .flatten()
        .map(|old| (old.width(), old.height()));
    // Bound allocations and pixel conversion before they happen. Replacing a
    // buffer, including clearing it, still costs one full destination image.
    let available = buffer_space(buffers, budget.live_limit).min(budget.work_remaining);
    let source = match resource {
        Some(ScriptResource::Buffer { name }) => {
            if let Some(source) = buffers.get(name) {
                let copy = source
                    .as_ref()
                    .map(|src| budget.snapshot(src, available))
                    .transpose()?;
                buffers.insert(destination.clone(), copy);
                return Ok(());
            }
            None
        }
        Some(ScriptResource::Pixels(pixels)) if pixels.is_empty() => {
            buffers.insert(destination.clone(), None);
            return Ok(());
        }
        Some(resource) => resource_pixmap(resource, text, timestamp_seconds, &op.font, available)?,
        None => None,
    };
    let image = match (source, previous_size) {
        (Some(source), _) => source,
        (None, Some((width, height))) => new_buffer(width, height, available)?,
        (None, None) => return Ok(()),
    };
    budget.work_remaining -= image.data().len();
    buffers.insert(destination.clone(), Some(image));
    Ok(())
}

/// Shared by whole-image draws, quad textures, buffer copies, and pixel reads.
fn resource_pixmap(
    resource: &ScriptResource,
    text: &TextRasterizer,
    timestamp_seconds: f64,
    font: &ScriptFont,
    available: usize,
) -> Result<Option<Pixmap>, ScriptRasterError> {
    match resource {
        ScriptResource::Background {
            width,
            height,
            color,
            line,
        } => {
            let bounds = background_bounds(*width, *height)?;
            let mut map = new_buffer(*width, *height, available)?;
            let mut paint = Paint::default();
            paint.set_color(figure_color(Some(*color), 1.0));
            paint_background(
                &mut map,
                bounds,
                *line,
                &paint,
                Transform::from_translate(-bounds.left(), -bounds.top()),
            );
            Ok(Some(map))
        }
        ScriptResource::Pixels(image) if image.is_empty() => Ok(None),
        ScriptResource::Pixels(image) => {
            if image.rgba.len() > available {
                return Err(ScriptRasterError::BufferBudget);
            }
            let size = tiny_skia::IntSize::from_wh(image.width as u32, image.height as u32)
                .ok_or(ScriptRasterError::InvalidDimensions)?;
            Pixmap::from_vec(premultiplied_rgba(&image.rgba), size)
                .map(Some)
                .ok_or(ScriptRasterError::InvalidDimensions)
        }
        ScriptResource::Buffer { .. } => Ok(None),
        // A path-only plan can still reference an absent optional asset. A
        // present but undecodable image must not silently become transparent.
        ScriptResource::Image { path } if !Path::new(path.as_ref()).is_file() => Ok(None),
        ScriptResource::Image { path } => cached_script_image(Path::new(path.as_ref()))
            .ok_or_else(|| ScriptRasterError::ImageDecode(path.to_string()))
            .and_then(|pixels| {
                let size = tiny_skia::IntSize::from_wh(pixels.width as u32, pixels.height as u32)
                    .ok_or(ScriptRasterError::InvalidDimensions)?;
                if pixels.rgba.len() > available {
                    return Err(ScriptRasterError::BufferBudget);
                }
                Pixmap::from_vec(premultiplied_rgba(&pixels.rgba), size)
                    .map(Some)
                    .ok_or(ScriptRasterError::InvalidDimensions)
            }),
        _ => {
            let draw = ScriptDraw {
                after_effect: 0,
                transform: ScriptTransform::default(),
                font: font.clone(),
                resource: Some(resource.clone()),
                quad: None,
                blend: ScriptBlend::Normal,
                target: ScriptDrawTarget::Frame,
                antialias: true,
                culling: false,
            };
            if matches!(resource, ScriptResource::Figure { .. }) {
                figure_pixmap(&draw, available).map(Some)
            } else {
                text_pixmap(&text_frame(&draw, text, timestamp_seconds)?, available).map(Some)
            }
        }
    }
}

fn decode_script_image(path: &Path) -> Option<freya_nle_core::exo::ScriptPixels> {
    cached_script_image(path).map(|pixels| (*pixels).clone())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ScriptFileStamp {
    len: u64,
    modified: std::time::SystemTime,
}

fn script_file_stamp(path: &Path) -> Option<ScriptFileStamp> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    Some(ScriptFileStamp {
        len: metadata.len(),
        modified,
    })
}

thread_local! {
    /// Decoded script images are reused across frames. The old path decoded
    /// the same PNG again for every animation frame and every pixel retry.
    static SCRIPT_IMAGE_CACHE: RefCell<HashMap<PathBuf, (ScriptFileStamp, Arc<ScriptPixels>)>> =
        RefCell::new(HashMap::new());
    static SCRIPT_AUDIO_DECODERS: RefCell<HashMap<PathBuf, (ScriptFileStamp, freya_nle_media::AudioDecoder)>> =
        RefCell::new(HashMap::new());
    static SCRIPT_MOVIE_DECODERS: RefCell<HashMap<PathBuf, (ScriptFileStamp, freya_nle_media::VideoDecoder)>> =
        RefCell::new(HashMap::new());
}

fn cached_script_image(path: &Path) -> Option<Arc<ScriptPixels>> {
    const MAX_SCRIPT_IMAGE_CACHE: usize = 16;
    const MAX_SCRIPT_IMAGE_CACHE_BYTES: usize = 64 << 20;
    let stamp = script_file_stamp(path);
    let key = path.to_path_buf();
    if let Some(stamp) = stamp
        && let Some(pixels) = SCRIPT_IMAGE_CACHE.with(|cache| {
            cache
                .borrow()
                .get(&key)
                .filter(|(cached_stamp, _)| *cached_stamp == stamp)
                .map(|(_, pixels)| Arc::clone(pixels))
        })
    {
        return Some(pixels);
    }
    let pixels = Arc::new(decode_script_image_uncached(path)?);
    if let Some(stamp) = stamp {
        SCRIPT_IMAGE_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.remove(&key);
            let image_bytes = pixels.rgba.len();
            let mut retained_bytes = cache
                .values()
                .map(|(_, pixels)| pixels.rgba.len())
                .sum::<usize>();
            if image_bytes > MAX_SCRIPT_IMAGE_CACHE_BYTES {
                return;
            }
            while !cache.is_empty()
                && (cache.len() >= MAX_SCRIPT_IMAGE_CACHE
                    || retained_bytes.saturating_add(image_bytes) > MAX_SCRIPT_IMAGE_CACHE_BYTES)
            {
                let Some(oldest) = cache.keys().next().cloned() else {
                    break;
                };
                if let Some((_, removed)) = cache.remove(&oldest) {
                    retained_bytes = retained_bytes.saturating_sub(removed.rgba.len());
                }
            }
            if retained_bytes.saturating_add(image_bytes) <= MAX_SCRIPT_IMAGE_CACHE_BYTES {
                cache.insert(key, (stamp, Arc::clone(&pixels)));
            }
        });
    }
    Some(pixels)
}

fn decode_script_image_uncached(path: &Path) -> Option<freya_nle_core::exo::ScriptPixels> {
    let frame = freya_nle_media::decode_image(path).ok()?;
    Some(freya_nle_core::exo::ScriptPixels {
        width: i64::from(frame.width),
        height: i64::from(frame.height),
        rgba: frame.rgba,
    })
}

fn decode_script_audio(path: &Path, frame: i32, fps: f64) -> Option<ScriptAudio> {
    let Some(stamp) = script_file_stamp(path) else {
        let mut decoder = freya_nle_media::AudioDecoder::open_local_native(path).ok()?;
        return decode_script_audio_window(&mut decoder, frame, fps);
    };
    SCRIPT_AUDIO_DECODERS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache
            .get(path)
            .is_some_and(|(cached_stamp, _)| *cached_stamp != stamp)
        {
            cache.remove(path);
        }
        if !cache.contains_key(path) {
            if cache.len() >= 8 {
                cache.clear();
            }
            let decoder = freya_nle_media::AudioDecoder::open_local_native(path).ok()?;
            cache.insert(path.to_path_buf(), (stamp, decoder));
        }
        let decoder = &mut cache.get_mut(path)?.1;
        decode_script_audio_window(decoder, frame, fps)
    })
}

fn decode_script_audio_window(
    decoder: &mut freya_nle_media::AudioDecoder,
    frame: i32,
    fps: f64,
) -> Option<ScriptAudio> {
    let rate = decoder.sample_rate();
    let (start, count) = ScriptAudio::sample_window(frame, fps, rate)?;
    let mut block = decoder.decode_window(start, count).ok()?;
    if decoder.source_channels() == 1 {
        // The playback resampler spreads a mono centre over two channels
        // at -3 dB. The classic file callback reads that channel directly.
        for value in &mut block.samples {
            *value *= std::f32::consts::SQRT_2;
        }
    }
    ScriptAudio::from_stereo(rate, &block.samples)
}

fn decode_script_movie(path: &Path, time: f64, alpha: bool) -> Option<ScriptMovie> {
    let Some(stamp) = script_file_stamp(path) else {
        let mut decoder = freya_nle_media::VideoDecoder::open_local(path).ok()?;
        return decode_script_movie_frame(&mut decoder, time, alpha);
    };
    SCRIPT_MOVIE_DECODERS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache
            .get(path)
            .is_some_and(|(cached_stamp, _)| *cached_stamp != stamp)
        {
            cache.remove(path);
        }
        if !cache.contains_key(path) {
            if cache.len() >= 4 {
                cache.clear();
            }
            let decoder = freya_nle_media::VideoDecoder::open_local(path).ok()?;
            cache.insert(path.to_path_buf(), (stamp, decoder));
        }
        let decoder = &mut cache.get_mut(path)?.1;
        decode_script_movie_frame(decoder, time, alpha)
    })
}

fn decode_script_movie_frame(
    decoder: &mut freya_nle_media::VideoDecoder,
    time: f64,
    alpha: bool,
) -> Option<ScriptMovie> {
    let (width, height) = decoder.dimensions();
    let bytes = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    let bytes = bytes.checked_mul(4)?;
    if width == 0
        || height == 0
        || i64::from(width) > freya_nle_core::exo::MAX_SCRIPT_DIMENSION
        || i64::from(height) > freya_nle_core::exo::MAX_SCRIPT_DIMENSION
        || bytes > ScriptMovie::MAX_BYTES
    {
        return None;
    }
    let duration = decoder.duration_seconds()?;
    let frame = decoder.decode_nearest(time).ok()?;
    if (frame.width, frame.height) != (width, height) || frame.rgba.len() != bytes {
        return None;
    }
    let mut rgba = frame.rgba;
    if !alpha {
        // The default classic mode returns an opaque picture even for a
        // source that carries transparency. With alpha, keep decoded RGBA.
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
    }
    Some(ScriptMovie {
        pixels: Arc::new(ScriptPixels {
            width: width.into(),
            height: height.into(),
            rgba,
        }),
        duration,
    })
}

/// Lets `obj.load("text", …)` report the same dimensions its text raster will use.
pub fn script_text_measure(text: TextRasterizer) -> std::rc::Rc<dyn ScriptTextMeasure> {
    std::rc::Rc::new(ScriptTextMeasurer(text))
}

struct ScriptTextMeasurer(TextRasterizer);

impl ScriptTextMeasure for ScriptTextMeasurer {
    fn measure(
        &self,
        font: &ScriptFont,
        text: &str,
        speed: f64,
        time: f64,
        align: i64,
    ) -> Option<(i64, i64)> {
        if align >= 9 {
            return None;
        }
        let content = visible_text(text, speed, time);
        let plan = script_text_plan(font, align, &content);
        self.0
            .measure(&plan)
            .ok()
            .map(|(width, height)| (i64::from(width), i64::from(height)))
    }
}

fn with_media(budget: ScriptDrawBudget, text: &TextRasterizer) -> ScriptDrawBudget {
    budget
        .with_image_decoder(decode_script_image)
        .with_audio_decoder(decode_script_audio)
        .with_movie_decoder(decode_script_movie)
        .with_text_measure(script_text_measure(text.clone()))
}

/// Resolve object pixel requests within the original layer's instruction budget.
pub fn evaluate_script_layer(
    plan: &ScriptRenderPlan,
    budget: ScriptDrawBudget,
    text: &TextRasterizer,
) -> Result<ScriptDrawOutput, String> {
    evaluate_with_frame(
        plan,
        &with_media(budget, text),
        text,
        &mut ScriptFrameBuffer::default(),
    )
}

fn evaluate_with_frame(
    plan: &ScriptRenderPlan,
    budget: &ScriptDrawBudget,
    text: &TextRasterizer,
    frame: &mut ScriptFrameBuffer<'_>,
) -> Result<ScriptDrawOutput, String> {
    let mut inputs = RetryInputs::default();
    let mut remaining = MAX_BUFFER_BYTES;
    loop {
        match plan.evaluate_raster(budget, None, inputs.object.clone(), &inputs.frames) {
            Ok(output) => return Ok(output),
            Err(error) => inputs.resolve(error, plan, budget, text, frame, &mut remaining)?,
        }
    }
}

#[derive(Default)]
struct RetryInputs {
    object: Option<Arc<ScriptPixels>>,
    frames: Vec<Arc<ScriptPixels>>,
}

impl RetryInputs {
    fn resolve(
        &mut self,
        error: ScriptDrawError,
        plan: &ScriptRenderPlan,
        budget: &ScriptDrawBudget,
        text: &TextRasterizer,
        frame: &mut ScriptFrameBuffer<'_>,
        remaining: &mut usize,
    ) -> Result<(), String> {
        match &error {
            ScriptDrawError::NeedsAudio => {
                let read = frame
                    .audio
                    .as_mut()
                    .ok_or_else(|| ScriptDrawError::NeedsAudio.to_string())?;
                if !budget.supply_audio(read()?) {
                    return Err("script requested timeline audio twice".into());
                }
                return Ok(());
            }
            ScriptDrawError::NeedsPixels { .. } => {}
            _ => return Err(error.to_string()),
        }
        let screen = (plan.screen.0 as u32, plan.screen.1 as u32);
        // Reads separated by a frame draw need a fresh snapshot of that
        // prefix. Bound both replay count and the bytes retained across VMs.
        let screen_read = matches!(&error,
            ScriptDrawError::NeedsPixels { buffer: Some(b), .. } if b.name.as_ref() == "frm"
        );
        if screen_read {
            if self.frames.len() >= 8
                || u64::from(screen.0) * u64::from(screen.1) > (*remaining / 4) as u64
            {
                return Err("frame pixel replay budget exceeded".into());
            }
        } else if self.object.is_some() {
            return Err(error.to_string());
        }
        let pixels = request_pixels(&error, text, 0.0, screen, frame)?;
        *remaining = remaining
            .checked_sub(pixels.rgba.len())
            .ok_or("pixel replay budget exceeded")?;
        if screen_read {
            self.frames.push(Arc::new(pixels));
        } else {
            self.object = Some(Arc::new(pixels));
        }
        Ok(())
    }
}

/// The object image a pixel-reading script sees: its current resource, rasterized
/// whole at the resource's own size, in straight RGBA. A script buffer is rebuilt from
/// the draws and transfers that produced it at the read.
///
/// Callers probing for pixels only need their availability. Layer evaluation uses the
/// fallible path so it can report the original raster error.
pub fn pixels_for_plan(
    error: &ScriptDrawError,
    text: &TextRasterizer,
    timestamp_seconds: f64,
    screen: (u32, u32),
) -> Option<freya_nle_core::exo::ScriptPixels> {
    request_pixels(
        error,
        text,
        timestamp_seconds,
        screen,
        &mut ScriptFrameBuffer::default(),
    )
    .ok()
}

fn request_pixels(
    error: &ScriptDrawError,
    text: &TextRasterizer,
    timestamp_seconds: f64,
    screen: (u32, u32),
    frame: &mut ScriptFrameBuffer<'_>,
) -> Result<freya_nle_core::exo::ScriptPixels, String> {
    let ScriptDrawError::NeedsPixels {
        resource,
        font,
        buffer,
    } = error
    else {
        return Err(error.to_string());
    };
    if let Some(request) = buffer {
        // A retry can see its own preceding writes but must not publish them.
        let previous = frame.overlay.clone();
        let rendered = render_sequence(
            &request.draws,
            &request.ops,
            MAX_BUFFER_BYTES,
            screen,
            text,
            timestamp_seconds,
            frame,
        );
        frame.overlay = previous;
        let mut rendered = rendered.map_err(|error| error.to_string())?;
        let map = rendered
            .buffers
            .remove(&request.name)
            .ok_or_else(|| format!("script buffer {:?} holds no image", request.name))?;
        let Some(map) = map else {
            return Ok(freya_nle_core::exo::ScriptPixels::empty());
        };
        return Ok(freya_nle_core::exo::ScriptPixels {
            width: i64::from(map.width()),
            height: i64::from(map.height()),
            rgba: if request.name.as_ref() == "frm" {
                map.take()
            } else {
                straight_alpha_rgba(map.data())
            },
        });
    }
    let resource = resource.as_ref().ok_or_else(|| error.to_string())?;
    let map = resource_pixmap(resource, text, timestamp_seconds, font, MAX_BUFFER_BYTES)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| error.to_string())?;
    Ok(freya_nle_core::exo::ScriptPixels {
        width: i64::from(map.width()),
        height: i64::from(map.height()),
        rgba: straight_alpha_rgba(map.data()),
    })
}

/// One sequence's frame canvas and the buffers it built.
struct RenderedScript {
    canvas: Pixmap,
    buffers: ScriptBuffers,
}

/// Evaluate and render a custom object against this layer's scene prefix.
pub fn rasterize_script_layer(
    plan: &ScriptRenderPlan,
    text: &TextRasterizer,
    frame: &mut ScriptFrameBuffer<'_>,
) -> Result<VideoFrame, String> {
    let budget = with_media(ScriptDrawBudget::for_raster(), text);
    let output = evaluate_with_frame(plan, &budget, text, frame)?;
    let screen = (plan.screen.0 as u32, plan.screen.1 as u32);
    let previous = frame.overlay.clone();
    let result = rasterize_with_frame(&output, screen, text, 0.0, frame);
    if result.is_err() {
        frame.overlay = previous;
    }
    result.map_err(|e| e.to_string())
}

/// Composes one evaluation's draws into a frame-sized texture.
pub fn rasterize_script_object(
    output: &ScriptDrawOutput,
    screen: (u32, u32),
    text: &TextRasterizer,
    timestamp_seconds: f64,
) -> Result<VideoFrame, ScriptRasterError> {
    let mut backdrop = ScriptFrameBuffer::default();
    let object = rasterize_with_frame(output, screen, text, timestamp_seconds, &mut backdrop)?;
    if backdrop.overlay.is_some() {
        return Err(ScriptRasterError::FrameBuffer(
            "screen pixel writes require a frame destination".into(),
        ));
    }
    Ok(object)
}

fn rasterize_with_frame(
    output: &ScriptDrawOutput,
    screen: (u32, u32),
    text: &TextRasterizer,
    timestamp_seconds: f64,
    frame: &mut ScriptFrameBuffer<'_>,
) -> Result<VideoFrame, ScriptRasterError> {
    let rendered = render_sequence(
        &output.draws,
        &output.buffer_ops,
        MAX_BUFFER_BYTES,
        screen,
        text,
        timestamp_seconds,
        frame,
    )?;
    Ok(VideoFrame {
        revision: freya_nle_media::next_frame_revision(),
        width: screen.0,
        height: screen.1,
        rgba: straight_alpha_rgba(rendered.canvas.data()),
        timestamp_seconds,
    })
}

/// Plays draws and their interleaved buffer transfers into a scene-sized canvas.
///
/// Shared by the frame composite and by a pixel read of a buffer: both need the same
/// sequence applied in the same order. Buffers are charged against one byte budget, so a
/// script cannot retain hundreds of full-size copies.
fn render_sequence(
    draws: &[ScriptDraw],
    buffer_ops: &[ScriptBufferOp],
    limit: usize,
    screen: (u32, u32),
    text: &TextRasterizer,
    timestamp_seconds: f64,
    frame: &mut ScriptFrameBuffer<'_>,
) -> Result<RenderedScript, ScriptRasterError> {
    let (width, height) = screen;
    if width == 0
        || height == 0
        || width as f32 > MAX_RASTER_DIMENSION
        || height as f32 > MAX_RASTER_DIMENSION
    {
        return Err(ScriptRasterError::InvalidDimensions);
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_CANVAS_PIXELS {
        return Err(ScriptRasterError::InvalidDimensions);
    }
    let Some(mut canvas) = Pixmap::new(width, height) else {
        return Err(ScriptRasterError::AllocationFailed);
    };
    let center = Point::from_xy(width as f32 / 2.0, height as f32 / 2.0);
    // The buffers a script draws into or copies: the virtual buffer under "tmp", named
    // caches under "cache:…", and the current `copybuffer("obj", …)` snapshot.
    let mut buffers = ScriptBuffers::new();
    let mut budget = BufferBudget {
        live_limit: limit,
        work_remaining: limit,
    };
    let mut ops = buffer_ops.iter().peekable();
    for (index, draw) in draws.iter().enumerate() {
        while ops.peek().is_some_and(|op| op.after_draw <= index) {
            let op = ops.next().expect("peeked");
            apply_buffer_transfer(
                &mut buffers,
                op,
                &mut budget,
                screen,
                text,
                timestamp_seconds,
                (&mut canvas, frame),
            )?;
        }
        // A draw aimed at the virtual buffer lands there, not on the frame.
        if draw.target == ScriptDrawTarget::Temp {
            // Only a self-composite needs a copy of the old target. A preceding
            // transfer may have resized it to the source rather than the scene.
            let previous = buffers.remove("tmp").flatten();
            let mut buffer = match previous {
                Some(buffer) => buffer,
                None => new_buffer(width, height, buffer_space(&buffers, limit))?,
            };
            if matches!(&draw.resource, Some(ScriptResource::Buffer { name }) if name.as_ref() == "tmp")
            {
                let available = buffer_space(&buffers, limit).saturating_sub(buffer.data().len());
                buffers.insert("tmp".into(), Some(budget.snapshot(&buffer, available)?));
            }
            let midpoint =
                Point::from_xy(buffer.width() as f32 / 2.0, buffer.height() as f32 / 2.0);
            stamp_draw(
                &mut buffer,
                draw,
                midpoint,
                text,
                timestamp_seconds,
                &buffers,
                &mut budget,
            )?;
            buffers.insert("tmp".into(), Some(buffer));
            continue;
        }
        stamp_draw(
            &mut canvas,
            draw,
            center,
            text,
            timestamp_seconds,
            &buffers,
            &mut budget,
        )?;
    }
    for op in ops {
        apply_buffer_transfer(
            &mut buffers,
            op,
            &mut budget,
            screen,
            text,
            timestamp_seconds,
            (&mut canvas, frame),
        )?;
    }
    Ok(RenderedScript { canvas, buffers })
}

/// The live map excludes a destination that has already been released.
fn buffer_space(buffers: &ScriptBuffers, limit: usize) -> usize {
    buffers
        .values()
        .flatten()
        .fold(limit, |free, map| free.saturating_sub(map.data().len()))
}

fn new_buffer(width: u32, height: u32, available: usize) -> Result<Pixmap, ScriptRasterError> {
    if u64::from(width) * u64::from(height) > (available / 4) as u64 {
        return Err(ScriptRasterError::BufferBudget);
    }
    Pixmap::new(width, height).ok_or(ScriptRasterError::AllocationFailed)
}

/// The draw transform: translate to the screen position, then rotate and scale around
/// the `cx`/`cy` pivot, in ExEdit's units (degrees, 1.0 zoom, aspect in -1..=1).
fn draw_transform(draw: &ScriptDraw, center: Point) -> Transform {
    let transform = &draw.transform;
    let position = Point::from_xy(
        center.x + transform.ox as f32,
        center.y + transform.oy as f32,
    );
    let zoom = (transform.zoom.max(0.0) as f32).max(f32::MIN_POSITIVE);
    let aspect = transform.aspect.clamp(-1.0, 1.0) as f32;
    let scale_x = zoom * (1.0 - aspect.max(0.0));
    let scale_y = zoom * (1.0 + aspect.min(0.0));
    Transform::from_translate(position.x, position.y)
        // The object's centre offset is relative to its texture. Map that
        // point to the draw position, even at unit zoom and zero rotation.
        .pre_concat(Transform::from_rotate(transform.rz as f32))
        .pre_concat(Transform::from_scale(scale_x, scale_y))
        .pre_concat(Transform::from_translate(
            -transform.cx as f32,
            -transform.cy as f32,
        ))
}

fn blend_mode(blend: ScriptBlend) -> BlendMode {
    match blend {
        ScriptBlend::Normal => BlendMode::SourceOver,
        ScriptBlend::Add => BlendMode::Plus,
        ScriptBlend::Multiply => BlendMode::Multiply,
        ScriptBlend::Screen => BlendMode::Screen,
        ScriptBlend::Overlay => BlendMode::Overlay,
        ScriptBlend::Lighten => BlendMode::Lighten,
        ScriptBlend::Darken => BlendMode::Darken,
        ScriptBlend::Subtract | ScriptBlend::Luma | ScriptBlend::ColorDifference => {
            BlendMode::SourceOver
        }
        ScriptBlend::AlphaAdd
        | ScriptBlend::AlphaMax
        | ScriptBlend::AlphaSub
        | ScriptBlend::AlphaAdd2 => BlendMode::SourceOver,
    }
}

fn background_bounds(width: u32, height: u32) -> Result<Rect, ScriptRasterError> {
    if width.max(height) as f32 > MAX_RASTER_DIMENSION {
        return Err(ScriptRasterError::InvalidDimensions);
    }
    let (w, h) = (width as f32, height as f32);
    Rect::from_xywh(-w / 2.0, -h / 2.0, w, h).ok_or(ScriptRasterError::InvalidDimensions)
}

fn paint_background(
    canvas: &mut Pixmap,
    bounds: Rect,
    line: u32,
    paint: &Paint,
    transform: Transform,
) {
    let d = line as f32;
    if line > 0
        && let Some(inner) = Rect::from_ltrb(
            bounds.left() + d,
            bounds.top() + d,
            bounds.right() - d,
            bounds.bottom() - d,
        )
    {
        let mut path = PathBuilder::new();
        path.push_rect(bounds);
        path.push_rect(inner);
        canvas.fill_path(
            &path.finish().expect("two rectangles"),
            paint,
            FillRule::EvenOdd,
            transform,
            None,
        );
    } else {
        canvas.fill_rect(bounds, paint, transform, None);
    }
}

/// Built-in figure names as scripts write them: stock Japanese, the Chinese pack, and
/// the plain Latin spellings some tools emit. The kinds and side counts mirror the
/// object-file import's `FIGURE_TYPES` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FigureKind {
    Rectangle,
    Polygon(u32),
    Star,
}

fn figure_kind(name: &str) -> Option<FigureKind> {
    match name {
        "矩形" | "四角形" | "四边形" | "square" | "rectangle" => {
            Some(FigureKind::Rectangle)
        }
        "円" | "圆" | "圆形" | "circle" => Some(FigureKind::Polygon(CIRCLE_SIDES)),
        "三角形" | "triangle" => Some(FigureKind::Polygon(3)),
        "五角形" | "五边形" | "pentagon" => Some(FigureKind::Polygon(5)),
        "六角形" | "六边形" | "hexagon" => Some(FigureKind::Polygon(6)),
        "星型" | "星形" | "星" | "star" => Some(FigureKind::Star),
        _ => None,
    }
}

/// Appends figure vertices to a path, applying the resource aspect scale. A rounded
/// corner entry carries its apex as a quad_to control point.
fn append_vertices(
    builder: &mut PathBuilder,
    vertices: &[(Point, Option<Point>)],
    scale_x: f32,
    scale_y: f32,
) {
    let Some((first, _)) = vertices.first() else {
        return;
    };
    builder.move_to(first.x * scale_x, first.y * scale_y);
    for (point, control) in &vertices[1..] {
        let (x, y) = (point.x * scale_x, point.y * scale_y);
        match control {
            Some(apex) => builder.quad_to(apex.x * scale_x, apex.y * scale_y, x, y),
            None => builder.line_to(x, y),
        }
    }
}

fn draw_figure(
    canvas: &mut Pixmap,
    draw: &ScriptDraw,
    center: Point,
) -> Result<(), ScriptRasterError> {
    let Some(ScriptResource::Figure {
        name,
        color,
        size,
        line,
        round,
        aspect,
    }) = &draw.resource
    else {
        return Ok(());
    };
    let Some(kind) = figure_kind(name) else {
        return Err(ScriptRasterError::UnsupportedFigure(name.to_string()));
    };
    // The resource's own aspect squeezes the figure geometry; the transform's aspect
    // squeezes the placement. Both apply, as they do in ExEdit.
    let aspect = aspect.clamp(-1.0, 1.0);
    let radius = (*size).max(0.0);
    let scale_x = (1.0 - aspect.max(0.0)) as f32;
    let scale_y = (1.0 + aspect.min(0.0)) as f32;
    let vertices = figure_vertices(kind, radius as f32, *round);
    let mut builder = PathBuilder::new();
    append_vertices(&mut builder, &vertices, scale_x, scale_y);
    builder.close();
    let Some(path) = builder.finish() else {
        return Ok(());
    };
    let color = figure_color(*color, draw.transform.alpha as f32);
    let mut paint = Paint {
        anti_alias: draw.antialias,
        blend_mode: blend_mode(draw.blend),
        ..Paint::default()
    };
    paint.set_color(color);
    let transform = draw_transform(draw, center);
    if draw.transform.alpha > 0.0 {
        canvas.fill_path(&path, &paint, FillRule::Winding, transform, None);
    }
    if *line > 0.0 {
        let stroke = Stroke {
            width: (*line).max(0.0) as f32,
            line_cap: tiny_skia::LineCap::Round,
            ..Stroke::default()
        };
        let mut stroke_paint = Paint {
            anti_alias: draw.antialias,
            blend_mode: blend_mode(draw.blend),
            ..Paint::default()
        };
        stroke_paint.set_color(color);
        canvas.stroke_path(&path, &stroke_paint, &stroke, transform, None);
    }
    Ok(())
}

/// Vertices of the figure in local coordinates, before the resource aspect.
fn figure_vertices(kind: FigureKind, radius: f32, round: bool) -> Vec<(Point, Option<Point>)> {
    let (sides, star) = match kind {
        FigureKind::Rectangle => (4, false),
        FigureKind::Polygon(sides) => (sides, false),
        FigureKind::Star => (5, true),
    };
    let count = if star { sides * 2 } else { sides } as usize;
    // ExEdit's 四角形 is the object's own rectangle: axis-aligned, corners at the
    // diagonals. The half step for even side counts is what the object-file import
    // (and the native shape renderer) apply for the same figure.
    let base_rotation = -PI / 2.0
        - if !star && sides.is_multiple_of(2) {
            PI / sides as f32
        } else {
            0.0
        };
    let mut vertices = Vec::with_capacity(count);
    for index in 0..count {
        let angle = if star {
            base_rotation + index as f32 * PI / sides as f32
        } else {
            base_rotation + index as f32 * 2.0 * PI / sides as f32
        };
        let scale = if star && index % 2 == 1 {
            STAR_INNER_RADIUS_PERCENT as f32 / 100.0
        } else {
            1.0
        };
        vertices.push(Point::from_xy(
            angle.cos() * radius * scale,
            angle.sin() * radius * scale,
        ));
    }
    if round && !star {
        round_corners(vertices, radius as f64 * ROUND_CORNER_FRACTION)
    } else {
        vertices.into_iter().map(|point| (point, None)).collect()
    }
}

/// Cuts each corner into a rounded join of the given radius. Returns path points
/// with each corner's apex as an optional quad_to control point.
fn round_corners(vertices: Vec<Point>, radius: f64) -> Vec<(Point, Option<Point>)> {
    let count = vertices.len();
    if count < 3 || radius <= 0.0 {
        return vertices.into_iter().map(|point| (point, None)).collect();
    }
    // One rounded corner = an edge point, a quad_to with the apex as control, and
    // the other edge point — the apex itself never sits on the path, so the corner
    // is actually rounded instead of retracing the sharp vertex.
    let mut rounded: Vec<(Point, Option<Point>)> = Vec::with_capacity(count * 3);
    for index in 0..count {
        let previous = vertices[(index + count - 1) % count];
        let current = vertices[index];
        let next = vertices[(index + 1) % count];
        let delta_previous = previous - current;
        let delta_next = next - current;
        let previous_length =
            (delta_previous.x * delta_previous.x + delta_previous.y * delta_previous.y).sqrt();
        let next_length = (delta_next.x * delta_next.x + delta_next.y * delta_next.y).sqrt();
        let limit = (previous_length.min(next_length) / 2.0).min(radius as f32);
        if limit <= 0.0 || previous_length <= 0.0 || next_length <= 0.0 {
            rounded.push((current, None));
            continue;
        }
        let entry = Point::from_xy(
            delta_previous.x / previous_length * limit,
            delta_previous.y / previous_length * limit,
        );
        let exit = Point::from_xy(
            delta_next.x / next_length * limit,
            delta_next.y / next_length * limit,
        );
        rounded.push((current + entry, None));
        rounded.push((current + exit, Some(current)));
    }
    rounded
}

fn figure_color(color: Option<i64>, alpha: f32) -> tiny_skia::Color {
    let (red, green, blue) = match color {
        Some(value) if (0..=0xffffff).contains(&value) => {
            let value = value as u32;
            (
                ((value >> 16) & 0xff) as u8,
                ((value >> 8) & 0xff) as u8,
                (value & 0xff) as u8,
            )
        }
        // ExEdit's default figure colour is white.
        _ => (255, 255, 255),
    };
    tiny_skia::Color::from_rgba8(
        red,
        green,
        blue,
        (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

/// Rasterizes one text draw to its frame, shared by the whole-resource stamp and the
/// quad mapping.
fn text_frame(
    draw: &ScriptDraw,
    text: &TextRasterizer,
    timestamp_seconds: f64,
) -> Result<VideoFrame, ScriptRasterError> {
    let Some(ScriptResource::Text {
        text: content,
        speed,
        time,
        align,
    }) = &draw.resource
    else {
        return Err(ScriptRasterError::TextRaster("no text resource".to_owned()));
    };
    if *align >= 9 {
        return Err(ScriptRasterError::UnsupportedText);
    }
    let content = visible_text(content, *speed, *time);
    let plan = text_plan(draw, &content);
    text.rasterize(&plan, timestamp_seconds)
        .map_err(|error| ScriptRasterError::TextRaster(error.to_string()))
}

fn visible_text(content: &str, speed: f64, time: f64) -> String {
    if speed > 0.0 {
        let characters = (speed * time.max(0.0)).floor().max(0.0) as usize;
        content.chars().take(characters).collect()
    } else {
        content.to_owned()
    }
}

/// Converts a rasterized frame into a premultiplied source pixmap.
fn text_pixmap(frame: &VideoFrame, available: usize) -> Result<Pixmap, ScriptRasterError> {
    if frame.rgba.len() > available {
        return Err(ScriptRasterError::BufferBudget);
    }
    Pixmap::from_vec(
        premultiplied_rgba(&frame.rgba),
        tiny_skia::IntSize::from_wh(frame.width, frame.height)
            .expect("frame dimensions are positive"),
    )
    .ok_or(ScriptRasterError::InvalidDimensions)
}

/// A figure resource rasterized whole, the texture a quad maps.
fn figure_pixmap(draw: &ScriptDraw, available: usize) -> Result<Pixmap, ScriptRasterError> {
    let Some(ScriptResource::Figure { size, aspect, .. }) = &draw.resource else {
        return Err(ScriptRasterError::InvalidDimensions);
    };
    let width = (size * 2.0 * (1.0 - aspect.max(0.0))).round().max(1.0) as u32;
    let height = (size * 2.0 * (1.0 + aspect.min(0.0))).round().max(1.0) as u32;
    if width as f32 > MAX_RASTER_DIMENSION || height as f32 > MAX_RASTER_DIMENSION {
        return Err(ScriptRasterError::InvalidDimensions);
    }
    let mut map = new_buffer(width, height, available)?;
    draw_figure(
        &mut map,
        draw,
        Point::from_xy(width as f32 / 2.0, height as f32 / 2.0),
    )?;
    Ok(map)
}

fn texture_origin(draw: &ScriptDraw, source_width: f32, source_height: f32) -> (f32, f32) {
    match draw.resource {
        Some(ScriptResource::Text { align, .. }) if (0..9).contains(&align) => (
            -(align % 3) as f32 * source_width / 2.0,
            -(align / 3) as f32 * source_height / 2.0,
        ),
        _ => (-source_width / 2.0, -source_height / 2.0),
    }
}

/// Object coordinates put y downwards, so the documented clockwise front face —
/// the order that reads clockwise on screen — has a positive shoelace area.
/// Twice the signed area of a convex quad, unclamped: zero means it covers nothing.
fn quad_area(points: &[Point; 4]) -> f32 {
    let mut area = 0.0;
    for index in 0..4 {
        let a = points[index];
        let b = points[(index + 1) % 4];
        area += (a.x * b.y) - (b.x * a.y);
    }
    area / 2.0
}

fn front_face(points: &[Point; 4]) -> bool {
    let area: f32 = (0..4)
        .map(|i| {
            let a = points[i];
            let b = points[(i + 1) % 4];
            a.x * b.y - b.x * a.y
        })
        .sum();
    area > 0.0
}

fn convex(points: &[Point; 4]) -> bool {
    let cross = [0, 1, 2, 3].map(|i| {
        let a = points[(i + 1) % 4] - points[i];
        let b = points[(i + 2) % 4] - points[(i + 1) % 4];
        a.x * b.y - a.y * b.x
    });
    cross.iter().all(|&c| c > 0.0) || cross.iter().all(|&c| c < 0.0)
}

fn quad_path(points: &[Point; 4]) -> Result<tiny_skia::Path, ScriptRasterError> {
    let mut builder = PathBuilder::new();
    builder.move_to(points[0].x, points[0].y);
    for point in &points[1..] {
        builder.line_to(point.x, point.y);
    }
    builder.close();
    builder.finish().ok_or(ScriptRasterError::UnsupportedQuad)
}

/// Places a source pixmap either whole under the draw transform (no quad) or mapped
/// onto the quad through the affine its corners define.
fn stamp_pixmap(
    canvas: &mut Pixmap,
    draw: &ScriptDraw,
    center: Point,
    source: &Pixmap,
    quad: Option<ScriptQuad>,
) -> Result<(), ScriptRasterError> {
    let (source_width, source_height) = (source.width() as f32, source.height() as f32);
    let (left, top) = texture_origin(draw, source_width, source_height);
    let (pattern_transform, coverage) = match quad {
        None => (Transform::from_translate(left, top), None),
        Some(quad) => {
            let points: [Point; 4] = quad
                .points
                .each_ref()
                .map(|point| Point::from_xy(point[0] as f32, point[1] as f32));
            // The texture rectangle the corners select: the whole resource, or the
            // sub-rectangle the uv coordinates name.
            let (s0, s1, s3) = match quad.uv {
                Some(uv) => (
                    Point::from_xy(uv[0] as f32, uv[1] as f32),
                    Point::from_xy(uv[2] as f32, uv[3] as f32),
                    Point::from_xy(uv[6] as f32, uv[7] as f32),
                ),
                None => (
                    Point::from_xy(0.0, 0.0),
                    Point::from_xy(source_width, 0.0),
                    Point::from_xy(0.0, source_height),
                ),
            };
            let du = s1 - s0;
            let dv = s3 - s0;
            let determinant = du.x * dv.y - dv.x * du.y;
            if !determinant.is_finite() || determinant.abs() < f32::EPSILON {
                return Err(ScriptRasterError::UnsupportedQuad);
            }
            // Solving M·du = p1-p0 and M·dv = p3-p0 for the 2x2 M.
            let b1 = points[1] - points[0];
            let b3 = points[3] - points[0];
            let a = (b1.x * dv.y - b3.x * du.y) / determinant;
            let c = (b3.x * du.x - b1.x * dv.x) / determinant;
            let b = (b1.y * dv.y - b3.y * du.y) / determinant;
            let d = (b3.y * du.x - b1.y * dv.x) / determinant;
            let e = points[0].x - a * s0.x - c * s0.y;
            let f = points[0].y - b * s0.x - d * s0.y;
            (
                Transform::from_row(a, b, c, d, e, f),
                Some(quad_path(&points)?),
            )
        }
    };
    let pattern = Pattern::new(
        source.as_ref(),
        SpreadMode::Pad,
        FilterQuality::Bilinear,
        draw.transform.alpha.clamp(0.0, 1.0) as f32,
        pattern_transform,
    );
    let paint = Paint {
        shader: pattern,
        blend_mode: blend_mode(draw.blend),
        anti_alias: draw.antialias,
        ..Paint::default()
    };
    let transform = draw_transform(draw, center);
    match coverage {
        None => {
            if let Some(rect) = Rect::from_xywh(left, top, source_width, source_height) {
                canvas.fill_rect(rect, &paint, transform, None);
            }
        }
        Some(path) => {
            canvas.fill_path(&path, &paint, FillRule::Winding, transform, None);
        }
    }
    Ok(())
}

/// The shared text rasterizer's plan for one script text draw. The font fields map
/// straight from `obj.setfont`; decorations 1–6 (shadow and outline weights) are the
/// documented approximation of ExEdit's decorated text.
fn text_plan(draw: &ScriptDraw, content: &str) -> TextRenderPlan {
    let alignment = match &draw.resource {
        Some(ScriptResource::Text { align, .. }) => *align,
        _ => 4,
    };
    script_text_plan(&draw.font, alignment, content)
}

fn script_text_plan(font: &ScriptFont, align: i64, content: &str) -> TextRenderPlan {
    let color = rgb_color(font.color.unwrap_or(0xffffff));
    let (outline, shadow) = match font.deco {
        1 | 2 => (
            (
                false,
                0.0,
                rgb_color(font.outline_color.unwrap_or(0x000000)),
            ),
            (
                true,
                font.size as f32 / 12.0,
                rgb_color(font.outline_color.unwrap_or(0x000000)),
            ),
        ),
        3..=6 => (
            (
                true,
                match font.deco {
                    4 => font.size as f32 / 16.0,
                    5 => font.size as f32 / 5.0,
                    // 3 and 6 are the normal and square weights.
                    _ => font.size as f32 / 8.0,
                },
                rgb_color(font.outline_color.unwrap_or(0x000000)),
            ),
            (false, 0.0, color),
        ),
        _ => ((false, 0.0, color), (false, 0.0, color)),
    };
    let alignment = match align % 3 {
        0 => freya_nle_core::api::TextAlignment::Left,
        2 => freya_nle_core::api::TextAlignment::Right,
        _ => freya_nle_core::api::TextAlignment::Center,
    };
    TextRenderPlan {
        content: content.to_owned(),
        runs: Vec::new(),
        runs_authoritative: false,
        font_family: font.name.to_string(),
        font_size: font.size as f32,
        bold: font.bold,
        italic: font.italic,
        letter_spacing: font.char_spacing as f32,
        line_spacing: font.line_spacing as f32,
        alignment,
        color,
        outline_enabled: outline.0,
        outline_color: outline.2,
        outline_width: outline.1,
        shadow_enabled: shadow.0,
        shadow_color: shadow.2,
        shadow_offset_x: shadow.1,
        shadow_offset_y: shadow.1,
        background_enabled: false,
        background_color: color,
        background_radius: 0.0,
        background_padding_x: 0.0,
        background_padding_y: 0.0,
        opacity: 1.0,
    }
}

fn rgb_color(value: i64) -> freya_nle_core::api::RgbaColor {
    let clamped = value.clamp(0, 0xffffff) as u32;
    freya_nle_core::api::RgbaColor {
        red: ((clamped >> 16) & 0xff) as u8,
        green: ((clamped >> 8) & 0xff) as u8,
        blue: (clamped & 0xff) as u8,
        alpha: 255,
    }
}

fn premultiplied_rgba(straight: &[u8]) -> Vec<u8> {
    let mut premultiplied = straight.to_vec();
    for pixel in premultiplied.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha == 255 {
            continue;
        }
        for channel in &mut pixel[..3] {
            *channel = ((u16::from(*channel) * alpha + 127) / 255).min(255) as u8;
        }
    }
    premultiplied
}

#[cfg(test)]
mod tests {
    use super::*;
    use freya_nle_core::exo::{
        ScriptDraw, ScriptFont, ScriptQuad, ScriptResource, ScriptTransform,
    };

    fn draw(resource: Option<ScriptResource>, transform: ScriptTransform) -> ScriptDraw {
        ScriptDraw {
            after_effect: 0,
            transform,
            font: ScriptFont::default(),
            resource,
            quad: None,
            blend: ScriptBlend::Normal,
            target: ScriptDrawTarget::Frame,
            antialias: true,
            culling: false,
        }
    }

    fn figure(name: &str, size: f64, color: Option<i64>) -> ScriptResource {
        ScriptResource::Figure {
            name: name.into(),
            color,
            size,
            line: 0.0,
            round: false,
            aspect: 0.0,
        }
    }

    fn output(draws: Vec<ScriptDraw>) -> ScriptDrawOutput {
        ScriptDrawOutput {
            implicit_draw: false,
            draws,
            effects: Vec::new(),
            options: Vec::new(),
            buffer_ops: Vec::new(),
            transform: ScriptTransform::default(),
        }
    }

    fn pixel(frame: &VideoFrame, x: u32, y: u32) -> [u8; 4] {
        let offset = ((y * frame.width + x) * 4) as usize;
        [
            frame.rgba[offset],
            frame.rgba[offset + 1],
            frame.rgba[offset + 2],
            frame.rgba[offset + 3],
        ]
    }

    fn text_rasterizer() -> TextRasterizer {
        TextRasterizer::new()
    }

    #[test]
    fn text_load_measures_the_same_visible_texture_it_draws() {
        let text = text_rasterizer();
        let plan = script_plan(
            r#"
            obj.setfont("Test", 48, 3)
            assert(obj.load("text", "First\nSecond", 2, 3))
            local w,h=obj.w,obj.h
            assert(w>0 and h>0)
            obj.ox=w/2
            obj.oy=h/2
            draw()
            "#,
        );
        let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
        let drawn = output.draws.last().unwrap();
        let frame = text_frame(drawn, &text, 0.0).unwrap();
        assert_eq!(
            (output.transform.ox as u32, output.transform.oy as u32),
            (frame.width / 2, frame.height / 2)
        );

        let speed_plan = script_plan(
            r#"obj.setfont("Test", 48); obj.load("text", "abcdef", 2, 2); assert(obj.w>0); obj.ox=obj.w; draw()"#,
        );
        let partial = evaluate_script_layer(&speed_plan, Default::default(), &text).unwrap();
        let partial_frame = text_frame(partial.draws.last().unwrap(), &text, 0.0).unwrap();
        assert_eq!(partial.transform.ox as u32, partial_frame.width);
    }

    #[test]
    fn text_alignment_anchors_the_texture_in_both_axes() {
        let mut source = Pixmap::new(4, 4).unwrap();
        source.fill(tiny_skia::Color::WHITE);
        for align in 0..9 {
            let draw = draw(
                Some(ScriptResource::Text {
                    text: "X".into(),
                    speed: 0.0,
                    time: 0.0,
                    align,
                }),
                ScriptTransform::default(),
            );
            let mut canvas = Pixmap::new(12, 12).unwrap();
            stamp_pixmap(&mut canvas, &draw, Point::from_xy(6.0, 6.0), &source, None).unwrap();
            let left = 6 - 2 * (align % 3);
            let top = 6 - 2 * (align / 3);
            for y in 0..12 {
                for x in 0..12 {
                    let covered = (left..left + 4).contains(&x) && (top..top + 4).contains(&y);
                    assert_eq!(
                        canvas.pixel(x as u32, y as u32).unwrap().alpha() > 0,
                        covered,
                        "align {align}, {x}/{y}"
                    );
                }
            }
        }
    }

    #[test]
    fn texture_errors_name_the_figure_and_reject_oversized_rasters() {
        let unknown = draw(
            Some(figure("no-such-figure", 8.0, None)),
            ScriptTransform::default(),
        );
        assert!(
            figure_pixmap(&unknown, MAX_BUFFER_BYTES)
                .unwrap_err()
                .to_string()
                .contains("no-such-figure")
        );
        let oversized = draw(
            Some(figure("circle", 4097.0, None)),
            ScriptTransform::default(),
        );
        assert!(matches!(
            figure_pixmap(&oversized, MAX_BUFFER_BYTES),
            Err(ScriptRasterError::InvalidDimensions)
        ));
    }

    #[test]
    fn zero_area_drawpoly_covers_nothing_instead_of_failing_the_object() {
        // A script that hands `obj.drawpoly` a table records a quad whose
        // coordinates all read as zero. Classic paints no pixels for it; the
        // rest of the object's draws still reach the frame.
        let mut empty = draw(
            Some(figure("circle", 2.0, None)),
            ScriptTransform::default(),
        );
        empty.quad = Some(ScriptQuad {
            points: [[0.0; 3]; 4],
            uv: None,
        });
        let mut visible = draw(
            Some(figure("circle", 2.0, None)),
            ScriptTransform::default(),
        );
        visible.quad = Some(ScriptQuad {
            points: [
                [8.0, 8.0, 0.0],
                [40.0, 8.0, 0.0],
                [40.0, 40.0, 0.0],
                [8.0, 40.0, 0.0],
            ],
            uv: None,
        });
        let frame =
            rasterize_script_object(&output(vec![empty]), (64, 64), &text_rasterizer(), 0.0)
                .unwrap();
        assert_eq!(
            pixel(&frame, 32, 32)[3],
            0,
            "the empty quad must paint nothing"
        );
        let frame =
            rasterize_script_object(&output(vec![visible]), (64, 64), &text_rasterizer(), 0.0)
                .unwrap();
        assert_eq!(
            (0..64u32 * 64)
                .map(|i| frame.rgba[(i * 4 + 3) as usize])
                .max(),
            Some(255),
            "a real quad still paints"
        );
    }

    #[test]
    fn temp_draws_use_the_transferred_image_center() {
        let mut tmp = draw(
            Some(figure("circle", 2.0, None)),
            ScriptTransform::default(),
        );
        tmp.target = ScriptDrawTarget::Temp;
        let show = draw(
            Some(ScriptResource::Buffer { name: "tmp".into() }),
            ScriptTransform::default(),
        );
        let mut plan = output(vec![tmp, show]);
        plan.buffer_ops.push(ScriptBufferOp {
            after_draw: 0,
            transfer: ScriptBufferTransfer::BufferFromResource {
                destination: "tmp".into(),
                resource: Some(ScriptResource::Pixels(std::sync::Arc::new(
                    freya_nle_core::exo::ScriptPixels {
                        width: 8,
                        height: 8,
                        rgba: vec![0; 8 * 8 * 4],
                    },
                ))),
            },
            font: ScriptFont::default(),
        });
        let frame = rasterize_script_object(&plan, (64, 64), &text_rasterizer(), 0.0).unwrap();
        assert_eq!(pixel(&frame, 32, 32)[3], 255);
    }

    fn script_plan(body: &str) -> ScriptRenderPlan {
        ScriptRenderPlan {
            options: Default::default(),
            saving: false,
            script_name: "snapshot".into(),
            body: body.into(),
            tracks: vec![],
            checks: vec![],
            param: None,
            dialog: None,
            module_dir: None,
            module_root: None,
            module_code_page: None,
            screen: (16, 16),
            fps: 30.0,
            layer: 1,
            object_id: 1,
            frame: 0,
            totalframe: 30,
            base: None,
            camera: None,
            pixels: None,
        }
    }

    #[test]
    fn audio_is_lazy_and_survives_object_and_screen_retries() {
        let text = text_rasterizer();
        let mut calls = 0;
        let mut audio = || {
            calls += 1;
            Ok(Arc::new(
                ScriptAudio::from_stereo(48_000, &[0.25, 0.25]).unwrap(),
            ))
        };
        let mut capture = || {
            Ok(ScriptPixels {
                width: 16,
                height: 16,
                rgba: [0, 255, 0, 255].repeat(256),
            })
        };
        let mut frame = ScriptFrameBuffer::new(&mut capture).with_audio(&mut audio);
        let unused = script_plan(
            "if false then getaudio(nil,'audiobuffer','pcm') end; load('figure','background',0)",
        );
        rasterize_script_layer(&unused, &text, &mut frame).unwrap();
        let plan = script_plan(
            r#"
            local n,rate,pcm=getaudio(nil,'audiobuffer','pcm')
            assert(n==1 and pcm[1]==8192)
            load('figure','background',0x123456)
            assert(getpixel(4,4)==0x123456)
            pixeloption('get','frm'); assert(getpixel(4,4)==0x00ff00)
            local count,_,bins=obj.getaudio(nil,'audiobuffer','fourier')
            assert(count==1024 and bins[1]==24576)
            load('figure','background',bins[1]+pcm[1])
        "#,
        );
        let rendered = rasterize_script_layer(&plan, &text, &mut frame).unwrap();
        assert_eq!(pixel(&rendered, 8, 8), [0, 128, 0, 255]);
        assert_eq!(calls, 1);
    }

    #[test]
    fn background_uses_scene_bounds_for_draws_reads_and_copies() {
        let text = text_rasterizer();
        for (name, suffix) in [
            ("纯色", "draw()"),
            ("背景", "copybuffer('tmp','obj'); load('tmp'); draw()"),
            ("background", "assert(getpixel(10,6)==0x369abc); draw()"),
            ("背景图", "effect('反转','上下翻转',true); draw()"),
        ] {
            let mut plan = script_plan(&format!(
                "obj.screen_w=1; obj.screen_h=2; load('figure','{name}',0x369abc,4); \
                 local w,h=getpixel(); assert(w==11 and h==7 and obj.w==11 and obj.h==7); {suffix}"
            ));
            plan.screen = (11, 7);
            let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
            let frame = rasterize_script_object(&output, (15, 11), &text, 0.0).unwrap();
            for y in 0..11 {
                for x in 0..15 {
                    let inside = (2..13).contains(&x) && (2..9).contains(&y);
                    assert_eq!(
                        pixel(&frame, x, y),
                        if inside { [54, 154, 188, 255] } else { [0; 4] },
                        "{name} at {x},{y}"
                    );
                }
            }
        }
    }

    #[test]
    fn background_uses_default_white_on_a_larger_target_and_solid_quads() {
        let text = text_rasterizer();
        let plan = script_plan(
            r#"
            setoption('dst','tmp',20,20); load('figure','纯色'); draw()
            setoption('dst','frm'); load('tmp'); draw()
            load('figure','背景',0xff0000); drawpoly(-4,-4,0, 4,-4,0, 2,4,0, -2,4,0)
        "#,
        );
        let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
        let frame = rasterize_script_object(&output, (20, 20), &text, 0.0).unwrap();
        assert_eq!(pixel(&frame, 1, 10), [0; 4]);
        assert_eq!(pixel(&frame, 2, 10), [255; 4]);
        assert_eq!(pixel(&frame, 10, 10), [255, 0, 0, 255]);
    }

    #[test]
    fn background_inset_uses_nominal_size_but_does_not_erase_the_destination() {
        let text = text_rasterizer();
        let plan = script_plan(
            r#"
            assert(not load('figure','纯色',0,0) and obj.w==0 and obj.h==0)
            load('figure','纯色',0x123456,4,2); draw()
            load('figure','背景',0xff0000,5,2)
            assert(getpixel(1,2)==0xff0000); local _,a=getpixel(2,2); assert(a==0); draw()
        "#,
        );
        let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
        let frame = rasterize_script_object(&output, (16, 16), &text, 0.0).unwrap();
        assert_eq!(pixel(&frame, 14, 2), [255, 0, 0, 255]);
        assert_eq!(pixel(&frame, 13, 2), [18, 52, 86, 255]);
        let resource = output.draws[0].resource.as_ref().unwrap();
        assert!(matches!(
            resource_pixmap(resource, &text, 0.0, &ScriptFont::default(), 1023),
            Err(ScriptRasterError::BufferBudget)
        ));
    }

    #[test]
    fn asymmetric_expansion_keeps_explicit_draw_anchored() {
        let plan = script_plan(
            r#"
            load('figure','square',0xff0000,2)
            effect('区域扩展','左',3,'上',1,'下',-1)
            assert(obj.w==7 and obj.h==5 and obj.cx==1.5 and obj.cy==0.5)
            draw()
        "#,
        );
        let text = text_rasterizer();
        let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
        let frame = rasterize_script_object(&output, (16, 16), &text, 0.0).unwrap();
        assert_eq!(pixel(&frame, 8, 8), [255, 0, 0, 255]);
        assert_eq!(pixel(&frame, 10, 8)[3], 0);
    }

    #[test]
    fn filters_change_only_later_draws_and_reads_and_preserve_cached_images() {
        let plan = script_plan(
            r#"
            load('figure','square',0xff0000,2); draw(-6,0)
            obj.effect('单色化','color',0x00ff00,'亮度保持',0)
            copybuffer('cache:green','obj'); draw(-2,0)
            effect('単色化','色',0x0000ff,'輝度を保持',false)
            effect('クリッピング','上',1,'下',1)
            assert(obj.w==4 and obj.h==2)
            local w,h=getpixel(); assert(w==4 and h==2)
            assert(getpixel(2,1)==0xff); draw(2,0)
            copybuffer('obj','cache:green'); draw(6,0)
        "#,
        );
        let text = text_rasterizer();
        let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
        let frame = rasterize_script_object(&output, (16, 16), &text, 0.0).unwrap();
        assert_eq!(pixel(&frame, 2, 8), [255, 0, 0, 255]);
        assert_eq!(pixel(&frame, 6, 8), [0, 255, 0, 255]);
        assert_eq!(pixel(&frame, 10, 8), [0, 0, 255, 255]);
        assert_eq!(pixel(&frame, 10, 6)[3], 0);
        assert_eq!(pixel(&frame, 14, 8), [0, 255, 0, 255]);
    }

    #[test]
    fn blur_expands_a_sprite_once_and_charges_temporary_images() {
        let mut plan = script_plan(
            r#"
            local pixels=getpixeldata(); putpixeldata(pixels); draw(-4,0)
            effect('ぼかし','範囲',1); assert(obj.w==6 and obj.h==6)
            draw(4,0)
        "#,
        );
        plan.pixels = Some(freya_nle_core::exo::ScriptPixels {
            width: 4,
            height: 4,
            rgba: vec![255; 4 * 4 * 4],
        });
        let text = text_rasterizer();
        let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
        let frame = rasterize_script_object(&output, (16, 16), &text, 0.0).unwrap();
        assert_eq!(pixel(&frame, 1, 8)[3], 0);
        assert_eq!(pixel(&frame, 9, 8), [255, 255, 255, 85]);
        assert_eq!(pixel(&frame, 12, 8)[3], 255);
        assert!(matches!(
            render_sequence(
                &output.draws,
                &output.buffer_ops,
                4 * 4 * 4 + 2 * 6 * 6 * 4 - 1,
                (16, 16),
                &text,
                0.0,
                &mut ScriptFrameBuffer::default(),
            ),
            Err(ScriptRasterError::BufferBudget)
        ));
    }

    #[test]
    fn rgb_split_moves_each_channel_and_normalizes_translucent_edges() {
        let text = text_rasterizer();
        let render = |mode, angle, strength| {
            let mut plan = script_plan(&format!(
                "local p=getpixeldata(); putpixeldata(p); effect('RGB分离','偏移量',1,'角度',{angle},'强度',{strength},'type',{mode}); assert(obj.w+obj.h==4)"
            ));
            plan.pixels = Some(freya_nle_core::exo::ScriptPixels {
                width: 1,
                height: 1,
                rgba: vec![120, 90, 60, 255],
            });
            let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
            rasterize_script_object(&output, (3, 3), &text, 0.0).unwrap()
        };
        let r = [120, 0, 0, 85];
        let g = [0, 90, 0, 85];
        let b = [0, 0, 60, 85];
        for (mode, expected) in [(0, [g, b, r]), (1, [b, g, r]), (2, [b, r, g])] {
            let frame = render(mode, 90, 100);
            assert_eq!([0, 1, 2].map(|x| pixel(&frame, x, 1)), expected);
        }
        let frame = render(4, 0, 100);
        assert_eq!(
            [0, 1, 2].map(|y| pixel(&frame, 1, y)),
            [[255, 0, 0, 85], [0, 255, 0, 85], [0, 0, 180, 85]]
        );
        let frame = render(0, 90, 0);
        assert_eq!(pixel(&frame, 1, 1), [120, 90, 60, 255]);
        assert_eq!(pixel(&frame, 0, 1), [0; 4]);
    }

    #[test]
    fn directional_blur_weights_repeated_taps_and_clips_fixed_edges() {
        use freya_nle_core::exo::ScriptFilter;
        let mut source = Pixmap::new(1, 1).unwrap();
        source.data_mut().copy_from_slice(&[128, 0, 0, 128]);
        let apply = |angle, fixed, budget| {
            filters::apply(
                source.clone(),
                ScriptFilter::DirectionalBlur {
                    radius: 1,
                    angle,
                    fixed,
                },
                (1, 1),
                1024,
                &mut { budget },
            )
        };
        assert_eq!(
            apply(0.0, true, 1024).unwrap().unwrap().data(),
            source.data()
        );
        let vertical = apply(0.0, false, 1024).unwrap().unwrap();
        let horizontal = apply(90.0, false, 1024).unwrap().unwrap();
        let alpha = |map: &Pixmap| {
            map.data()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| {
                    assert_eq!(p[0], p[3]);
                    p[3]
                })
                .collect::<Vec<_>>()
        };
        // Rounding +0.5 up gives three samples from +1 and two from -1.
        assert_eq!(alpha(&vertical), [0, 43, 0, 0, 57, 0, 0, 28, 0]);
        assert_eq!(alpha(&horizontal), [0, 0, 0, 43, 57, 28, 0, 0, 0]);
        assert!(matches!(
            apply(0.0, false, 107),
            Err(ScriptRasterError::BufferBudget)
        ));
    }

    #[test]
    fn luma_key_uses_one_sided_ramps_and_inclusive_hard_edges() {
        let text = text_rasterizer();
        let coverage = |mode, threshold, blur| {
            let mut plan = script_plan(&format!(
                "local p=getpixeldata(); putpixeldata(p); effect('亮度键','type',{mode},'基础亮度',{threshold},'模糊',{blur})"
            ));
            plan.pixels = Some(freya_nle_core::exo::ScriptPixels {
                width: 5,
                height: 1,
                rgba: vec![
                    0, 0, 0, 255, 64, 64, 64, 255, 128, 128, 128, 255, 255, 255, 255, 128, 0, 0, 0,
                    0,
                ],
            });
            let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
            let frame = rasterize_script_object(&output, (5, 1), &text, 0.0).unwrap();
            [0, 1, 2, 3, 4].map(|x| pixel(&frame, x, 0)[3])
        };
        assert_eq!(coverage(0, 2048, 2048), [0, 128, 255, 128, 0]);
        assert_eq!(coverage(1, 0, 4096), [255, 191, 127, 0, 0]);
        assert_eq!(coverage(2, 2048, 2048), [0, 128, 254, 0, 0]);
        assert_eq!(coverage(3, 2048, 1020), [0, 255, 255, 0, 0]);
        assert_eq!(coverage(2, 2056, 0), [0, 0, 255, 0, 0]);
        assert_eq!(coverage(0, 4096, 0), [0, 0, 0, 128, 0]);
        assert_eq!(coverage(1, -1, 0), [0; 5]);
    }

    #[test]
    fn color_correction_scales_luma_and_chroma_about_mid_gray() {
        let text = text_rasterizer();
        let render = |call: &str| {
            let mut plan = script_plan(&format!("local p=getpixeldata(); putpixeldata(p); {call}"));
            plan.pixels = Some(freya_nle_core::exo::ScriptPixels {
                width: 4,
                height: 1,
                rgba: vec![255, 0, 0, 255, 64, 64, 64, 255, 0, 0, 255, 128, 0, 0, 0, 0],
            });
            let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
            rasterize_script_object(&output, (4, 1), &text, 0.0).unwrap()
        };
        let neutral = render("effect('色调修正')");
        assert_eq!(neutral.rgba, render("effect('色調補正','色相',360)").rgba);
        let desaturated = render("effect('色调修正','色度',0)");
        assert_eq!(pixel(&desaturated, 0, 0), [76, 76, 76, 255]);
        assert_eq!(pixel(&desaturated, 1, 0), [64, 64, 64, 255]);
        assert_eq!(pixel(&desaturated, 2, 0), [30, 30, 30, 128]);
        assert_eq!(pixel(&desaturated, 3, 0), [0; 4]);
        let flat = render("effect('色调修正','对比度',0)");
        assert_eq!(pixel(&flat, 0, 0), [128, 128, 128, 255]);
        assert_eq!(pixel(&flat, 1, 0), [128, 128, 128, 255]);
        let bright = render("effect('色調補正','明るさ',125,'輝度',50)");
        assert_eq!(pixel(&bright, 1, 0), [96, 96, 96, 255]);
        let sat = render("effect('色调修正','亮度',40,'饱和化',1)");
        assert_eq!(pixel(&sat, 0, 0), [0, 0, 0, 255]);
        let raw = render("effect('色调修正','亮度',40,'饱和化',0)");
        assert_eq!(pixel(&raw, 0, 0), [102, 0, 0, 255]);
    }

    #[test]
    fn gradient_uses_pixel_centres_and_preserves_source_coverage() {
        let text = text_rasterizer();
        let render = |call: &str, pixel: [u8; 4]| {
            let mut plan = script_plan(&format!("local p=getpixeldata(); putpixeldata(p); {call}"));
            plan.pixels = Some(freya_nle_core::exo::ScriptPixels {
                width: 4,
                height: 4,
                rgba: pixel.repeat(16),
            });
            let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
            rasterize_script_object(&output, (4, 4), &text, 0.0).unwrap()
        };
        let frame = render(
            "effect('渐变','宽',2,'color',0xff0000,'color2',0x0000ff)",
            [0, 0, 0, 255],
        );
        assert_eq!(
            [0, 1, 2, 3].map(|y| pixel(&frame, 1, y)),
            [
                [255, 0, 0, 255],
                [191, 0, 64, 255],
                [64, 0, 191, 255],
                [0, 0, 255, 255]
            ]
        );
        let frame = render(
            "effect('グラデーション','角度',-90,'幅',0,'中心X',1,'color',0xff0000,'no_color2',1)",
            [0, 255, 0, 128],
        );
        assert_eq!(pixel(&frame, 2, 1), [255, 0, 0, 128]);
        assert_eq!(pixel(&frame, 3, 1), [0, 255, 0, 128]);
        let frame = render(
            "effect('Gradient','width',2,'no_color',1,'color2',0xff0000)",
            [0, 0, 255, 255],
        );
        assert_eq!(pixel(&frame, 1, 1), [64, 0, 191, 255]);
        let frame = render(
            "effect('Gradient','type',1,'width',2,'centerX',0.5,'centerY',0.5,'color',0,'color2',0xffffff)",
            [0, 0, 0, 255],
        );
        assert_eq!([0, 1, 2].map(|x| pixel(&frame, x, 2)[0]), [255, 128, 0]);
        let frame = render(
            "effect('渐变','color',0xffffff,'color2',0xffffff)",
            [0, 0, 0, 0],
        );
        assert_eq!(pixel(&frame, 1, 1), [0; 4]);
        for (mode, expected) in [
            (0, 128),
            (1, 160),
            (2, 0),
            (3, 56),
            (4, 136),
            (5, 80),
            (6, 128),
            (7, 64),
            (8, 128),
            (9, 64),
            (10, 33),
            (11, 129),
            (12, 96),
        ] {
            let frame = render(
                &format!(
                    "effect('渐变','color',0xc0c0c0,'color2',0xc0c0c0,'强度',50,'blend',{mode})"
                ),
                [64, 64, 64, 255],
            );
            assert_eq!(pixel(&frame, 1, 1)[0], expected, "blend {mode}");
        }
        let frame = render(
            "effect('渐变','color',0xffffff,'color2',0xffffff,'强度',25,'blend',11)",
            [32, 128, 224, 255],
        );
        assert_eq!(pixel(&frame, 1, 1), [96, 192, 255, 255]);
        let frame = render(
            "effect('渐变','color',0xff8080,'color2',0xff8080,'blend',12)",
            [0, 128, 255, 128],
        );
        assert_eq!(pixel(&frame, 1, 1), [255, 0, 128, 128]);
    }

    #[test]
    fn invert_flips_rows_and_separates_luma_chroma_and_alpha() {
        let text = text_rasterizer();
        let render = |call: &str| {
            let mut plan = script_plan(&format!("local p=getpixeldata(); putpixeldata(p); {call}"));
            plan.pixels = Some(freya_nle_core::exo::ScriptPixels {
                width: 2,
                height: 2,
                rgba: vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 128, 0, 0, 0, 0],
            });
            let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
            rasterize_script_object(&output, (2, 2), &text, 0.0).unwrap()
        };
        let frame = render("effect('反转','左右翻转','1','上下翻转','0')");
        assert_eq!(pixel(&frame, 0, 0), [0, 255, 0, 255]);
        assert_eq!(pixel(&frame, 1, 1), [0, 0, 255, 128]);
        let frame = render("effect('反転','左右反転',true,'上下反転',1,'透明度反転',1)");
        assert_eq!(pixel(&frame, 0, 0), [0, 0, 0, 255]);
        assert_eq!(pixel(&frame, 1, 0), [0, 0, 255, 127]);
        assert_eq!(pixel(&frame, 1, 1), [0, 0, 0, 0]);
        let frame = render("effect('反转','亮度反转',1)");
        assert_eq!(pixel(&frame, 0, 0), [255, 103, 103, 255]);
        let frame = render("effect('反转','色相反转',1)");
        assert_eq!(pixel(&frame, 0, 0), [0, 152, 152, 255]);
        let frame = render("effect('反转','亮度反转',1,'色相反转',1)");
        assert_eq!(pixel(&frame, 0, 0), [0, 255, 255, 255]);
        assert_eq!(pixel(&frame, 0, 1), [255, 255, 0, 128]);
    }

    #[test]
    fn diagonal_clip_uses_integer_origins_and_one_sided_band_feathers() {
        let text = text_rasterizer();
        let render = |call: &str| {
            let mut plan = script_plan(&format!("local p=getpixeldata(); putpixeldata(p); {call}"));
            plan.pixels = Some(freya_nle_core::exo::ScriptPixels {
                width: 6,
                height: 4,
                rgba: [255, 0, 0, 128].repeat(24),
            });
            let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
            rasterize_script_object(&output, (6, 4), &text, 0.0).unwrap()
        };
        let frame = render("effect('斜向裁剪','中心Y',1,'模糊',2)");
        assert_eq!(
            [0, 1, 2, 3].map(|y| pixel(&frame, 2, y)[3]),
            [128, 128, 119, 64]
        );
        assert_eq!(pixel(&frame, 2, 3), [255, 0, 0, 64]);
        for (width, expected) in [
            (0, [0, 0, 0, 64, 128, 128]),
            (2, [0, 0, 0, 64, 0, 0]),
            (-2, [128, 64, 0, 0, 0, 64]),
        ] {
            let frame = render(&format!(
                "effect('斜めクリッピング','角度',90,'幅',{width})"
            ));
            assert_eq!([0, 1, 2, 3, 4, 5].map(|x| pixel(&frame, x, 1)[3]), expected);
        }
        let frame = render("effect('斜向裁剪','角度',90,'宽',2,'模糊',0)");
        assert_eq!(
            [0, 1, 2, 3, 4, 5].map(|x| pixel(&frame, x, 1)[3]),
            [0, 0, 0, 128, 0, 0]
        );
        let frame = render("effect('斜向裁剪','中心X',0/0,'角度',-90)");
        assert!(frame.rgba.iter().all(|&v| v == 0));
    }

    #[test]
    fn mosaic_averages_premultiplied_blocks_including_the_partial_edge() {
        let mut plan =
            script_plan("local p=getpixeldata(); putpixeldata(p); effect('モザイク','サイズ',2)");
        plan.pixels = Some(freya_nle_core::exo::ScriptPixels {
            width: 3,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 255, 0, 0, 0, 0, 255, 255],
        });
        let text = text_rasterizer();
        let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
        let frame = rasterize_script_object(&output, (3, 1), &text, 0.0).unwrap();
        // The centre at x=1 splits the red pixel from transparent + blue.
        assert_eq!(frame.rgba, [255, 0, 0, 255, 0, 0, 255, 128, 0, 0, 255, 128]);
    }

    #[test]
    fn buffer_reads_replay_the_prefix_and_object_copies_survive_overwrites() {
        let plan = script_plan(
            r#"
                load('figure','circle',0x0000ff,4); copybuffer('cache:blue','obj')
                setoption('drawtarget','tempbuffer')
                load('figure','circle',0xff0000,4); draw()
                copybuffer('obj','tmp')
                copybuffer('tmp','cache:blue')
                local w,h=getpixel(); assert(w==16 and h==16)
                assert(getpixel(8,8)==0xff0000)
                setoption('drawtarget','framebuffer'); draw()
                copybuffer('obj','tmp'); draw(6,0)
            "#,
        );
        let text = text_rasterizer();
        let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
        let frame = rasterize_script_object(&output, (16, 16), &text, 0.0).unwrap();
        assert_eq!(pixel(&frame, 8, 8), [255, 0, 0, 255]);
        assert_eq!(pixel(&frame, 14, 8), [0, 0, 255, 255]);
    }

    #[test]
    fn numbered_blends_use_source_color_outside_the_overlap() {
        let text = text_rasterizer();
        for (mode, expected) in [
            (2, [0, 64, 128]),
            (5, [96, 65, 161]),
            (6, [192, 128, 192]),
            (7, [64, 64, 64]),
            (8, [50, 114, 178]),
            (9, [206, 78, 78]),
        ] {
            let plan = script_plan(&format!(
                "load('figure','square',0x4080c0,5);draw(-2,0);setoption('blend',{mode});load('figure','square',0xc04040,5);draw(2,0)"
            ));
            let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
            let frame = rasterize_script_object(&output, (16, 16), &text, 0.0).unwrap();
            assert_eq!(pixel(&frame, 4, 8), [64, 128, 192, 255]);
            assert_eq!(pixel(&frame, 11, 8), [192, 64, 64, 255]);
            let center = pixel(&frame, 8, 8);
            assert!(
                center[..3]
                    .iter()
                    .zip(expected)
                    .all(|(a, b)| a.abs_diff(b) <= 1),
                "mode {mode}: {center:?}"
            );
        }
    }

    #[test]
    fn virtual_alpha_modes_keep_distinct_alpha_and_color_contracts() {
        let text = text_rasterizer();
        let modes = [
            ("alpha_add", [153, 0, 102, 255]),
            ("alpha_max", [153, 0, 102, 192]),
            ("alpha_sub", [255, 0, 0, 64]),
            ("alpha_add2", [109, 0, 146, 255]),
        ];
        for (mode, expected) in modes {
            let plan = script_plan(&format!(
                "setoption('drawtarget','tempbuffer',4,2); load('tempbuffer'); pixeloption('type','rgb');
                 putpixel(2,1,255,0,0,192); putpixel(0,0,0,255,0,255); draw();
                 setoption('blend','{mode}'); putpixel(2,1,0,0,255,128); putpixel(0,0,0,0,0,0); draw();
                 load('tempbuffer')"
            ));
            let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
            let frame = rasterize_script_object(&output, (4, 2), &text, 0.0).unwrap();
            assert_eq!(pixel(&frame, 2, 1), expected, "{mode}");
            assert_eq!(pixel(&frame, 0, 0), [0, 255, 0, 255]);
            assert_eq!(output.draws[2].blend, ScriptBlend::Normal);
            assert_eq!(output.draws[2].target, ScriptDrawTarget::Frame);
        }
    }

    #[test]
    fn alpha_mask_scratch_is_clipped_and_charged_per_draw() {
        let text = text_rasterizer();
        let plan = script_plan(
            "setoption('drawtarget','tempbuffer',64,64);setoption('blend','alpha_add');load('figure','square',0xff0000,2);draw(31,0);draw(-31,0);load('tempbuffer')",
        );
        let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
        let render = |limit| {
            render_sequence(
                &output.draws,
                &output.buffer_ops,
                limit,
                (64, 64),
                &text,
                0.0,
                &mut ScriptFrameBuffer::default(),
            )
        };
        let full = 64 * 64 * 4;
        let image = render(full * 2 + 2 * 4 * 6 * 4).unwrap();
        assert_eq!(image.canvas.pixel(63, 32).unwrap().red(), 255);
        assert_eq!(image.canvas.pixel(0, 32).unwrap().red(), 255);
        assert!(matches!(
            render(full * 2 + 2 * 4 * 6 * 4 - 1),
            Err(ScriptRasterError::BufferBudget)
        ));
    }

    #[test]
    fn buffer_budget_includes_copies_but_releases_replaced_images() {
        let text = text_rasterizer();
        let transfer = |dest: &str| ScriptBufferOp {
            after_draw: 1,
            transfer: ScriptBufferTransfer::BufferFromResource {
                destination: dest.into(),
                resource: Some(ScriptResource::Buffer { name: "tmp".into() }),
            },
            font: ScriptFont::default(),
        };
        let mut temp = draw(Some(figure("circle", 2.0, None)), Default::default());
        temp.target = ScriptDrawTarget::Temp;
        let draws = [temp.clone()];
        let bytes = 8 * 8 * 4;
        let render = |draws: &[ScriptDraw], ops: &[ScriptBufferOp], limit| {
            render_sequence(
                draws,
                ops,
                limit,
                (8, 8),
                &text,
                0.0,
                &mut ScriptFrameBuffer::default(),
            )
        };
        let copies = [transfer("cache:a"), transfer("cache:a")];
        assert!(render(&draws, &copies, 2 * bytes).is_ok());
        assert!(matches!(
            render(&draws, &copies, 2 * bytes - 1),
            Err(ScriptRasterError::BufferBudget)
        ));
        assert!(matches!(
            render(&draws, &[], bytes - 1),
            Err(ScriptRasterError::BufferBudget)
        ));
        temp.resource = Some(ScriptResource::Buffer { name: "tmp".into() });
        assert!(render(std::slice::from_ref(&temp), &[], 2 * bytes).is_ok());
        // These fit the live limit, but not the cumulative copy allowance.
        assert!(matches!(
            render(&vec![temp.clone(); 3], &[], 2 * bytes),
            Err(ScriptRasterError::BufferBudget)
        ));
        assert!(matches!(
            render(std::slice::from_ref(&temp), &copies, 2 * bytes),
            Err(ScriptRasterError::BufferBudget)
        ));
        assert!(matches!(
            render(&[temp], &[], bytes),
            Err(ScriptRasterError::BufferBudget)
        ));
    }

    #[test]
    fn replacing_resource_buffers_charges_each_raster_and_pixel_conversion() {
        let text = text_rasterizer();
        for resource in [
            figure("circle", 2.0, None),
            ScriptResource::Pixels(
                freya_nle_core::exo::ScriptPixels {
                    width: 4,
                    height: 4,
                    rgba: vec![255; 64],
                }
                .into(),
            ),
        ] {
            let op = ScriptBufferOp {
                after_draw: 0,
                transfer: ScriptBufferTransfer::BufferFromResource {
                    destination: "cache:a".into(),
                    resource: Some(resource),
                },
                font: ScriptFont::default(),
            };
            let mut buffers = BTreeMap::new();
            let mut budget = BufferBudget {
                live_limit: 64,
                work_remaining: 128,
            };
            let mut canvas = Pixmap::new(4, 4).unwrap();
            let mut frame = ScriptFrameBuffer::default();
            for remaining in [64, 0] {
                apply_buffer_transfer(
                    &mut buffers,
                    &op,
                    &mut budget,
                    (4, 4),
                    &text,
                    0.0,
                    (&mut canvas, &mut frame),
                )
                .unwrap();
                assert_eq!(budget.work_remaining, remaining);
            }
            assert!(matches!(
                apply_buffer_transfer(
                    &mut buffers,
                    &op,
                    &mut budget,
                    (4, 4),
                    &text,
                    0.0,
                    (&mut canvas, &mut frame)
                ),
                Err(ScriptRasterError::BufferBudget)
            ));
        }
    }

    #[test]
    fn drawpoly_rejects_an_unrepresentable_third_uv_pair() {
        let mut item = draw(Some(figure("circle", 3.0, None)), Default::default());
        item.quad = Some(ScriptQuad {
            points: [
                [0.0, 0.0, 0.0],
                [4.0, 0.0, 0.0],
                [4.0, 4.0, 0.0],
                [0.0, 4.0, 0.0],
            ],
            uv: Some([0.0, 0.0, 4.0, 0.0, 2.0, 4.0, 0.0, 4.0]),
        });
        assert!(matches!(
            rasterize_script_object(&output(vec![item.clone()]), (8, 8), &text_rasterizer(), 0.0),
            Err(ScriptRasterError::UnsupportedQuad)
        ));
        item.quad.as_mut().unwrap().uv = Some([0.0; 8]);
        assert!(matches!(
            rasterize_script_object(&output(vec![item]), (8, 8), &text_rasterizer(), 0.0),
            Err(ScriptRasterError::UnsupportedQuad)
        ));
    }

    #[test]
    fn frame_pixels_replay_interleaved_copies_draws_and_reads_once_per_prefix() {
        let text = text_rasterizer();
        let plan = script_plan(
            r#"
            pixeloption('get','frm'); assert(getpixel(3,3)==0x102030)
            load('figure','square',0xff0000,2); copypixel(1,1,3,3)
            pixeloption('get','obj'); assert(getpixel(1,1)==0x102030)
            pixeloption('put','frm'); copypixel(0,0,1,1)
            draw(); pixeloption('get','frm'); assert(getpixel(8,8)==0xff0000)
            putpixel(8,8,0x00ff00,0); copybuffer('tmp','frm')
            putpixel(8,8,0x0000ff,0); load('tmp',6,6,4,4); draw(5,0)
            assert(getpixel(13,8)==0x00ff00 and getpixel(8,8)==0x0000ff)
            assert(getpixel(0,0)==0x102030)
        "#,
        );
        let mut calls = 0;
        let mut capture = || {
            calls += 1;
            Ok(ScriptPixels {
                width: 16,
                height: 16,
                rgba: [16, 32, 48, 0].repeat(16 * 16),
            })
        };
        let mut backdrop = ScriptFrameBuffer::new(&mut capture);
        let object = rasterize_script_layer(&plan, &text, &mut backdrop).unwrap();
        let writes = backdrop.into_overlay().unwrap();
        assert_eq!(calls, 1);
        assert_eq!(pixel(&object, 13, 8), [0, 255, 0, 255]);
        assert_eq!(pixel(&object, 8, 8), [0; 4]);
        assert_eq!(pixel(&writes, 8, 8), [0, 0, 255, 255]);
        assert_eq!(pixel(&writes, 0, 0), [16, 32, 48, 255]);
        assert_eq!(pixel(&writes, 13, 8), [0; 4]);
    }

    #[test]
    fn frame_pixel_replays_are_bounded_and_never_commit_failed_writes() {
        let text = text_rasterizer();
        let mut capture = || {
            Ok(ScriptPixels {
                width: 16,
                height: 16,
                rgba: vec![0; 1024],
            })
        };
        let mut backdrop = ScriptFrameBuffer::new(&mut capture);
        let plan = script_plan(
            "pixeloption('put','frm'); putpixel(3,4,0xff0000,0); pixeloption('get','frm'); for i=1,10 do draw(); getpixel(0,0) end",
        );
        let error = rasterize_script_layer(&plan, &text, &mut backdrop).unwrap_err();
        assert!(error.contains("replay budget"), "{error}");
        assert!(backdrop.into_overlay().is_none());
    }

    #[test]
    fn frame_captures_include_only_prior_draws_and_share_the_pixel_retry() {
        let text = text_rasterizer();
        let plan = script_plan(
            r#"
            copybuffer('tmp','frm')
            load('figure','square',0xff0000,2); draw(-4,0)
            load('framebuffer',2,6,4,4)
            assert(getpixel(1,1)==0xff0000)
            draw(4,0)
            load('tmp',2,6,4,4); draw(-4,0)
        "#,
        );
        let mut calls = 0;
        let mut capture = || {
            calls += 1;
            Ok(ScriptPixels {
                width: 16,
                height: 16,
                rgba: [30, 60, 90, 0].repeat(16 * 16),
            })
        };
        let frame = rasterize_script_layer(&plan, &text, &mut ScriptFrameBuffer::new(&mut capture))
            .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(pixel(&frame, 4, 8), [30, 60, 90, 255]);
        assert_eq!(pixel(&frame, 12, 8), [255, 0, 0, 255]);
        assert_eq!(pixel(&frame, 8, 8), [0; 4]);
    }

    #[test]
    fn frame_writes_charge_the_overlay_once_and_every_batch() {
        let mut backdrop = ScriptFrameBuffer::default();
        let mut canvas = Pixmap::new(4, 4).unwrap();
        let mut budget = BufferBudget {
            live_limit: 80,
            work_remaining: 80,
        };
        let write = [(0, [10, 20, 30, 255])];
        backdrop.write(&mut canvas, &write, &mut budget).unwrap();
        assert_eq!(budget.work_remaining, 8);
        backdrop.write(&mut canvas, &write, &mut budget).unwrap();
        assert_eq!(budget.work_remaining, 0);
        assert_eq!(
            backdrop.write(&mut canvas, &write, &mut budget),
            Err(ScriptRasterError::BufferBudget)
        );
        assert!(!backdrop.captured());
    }

    #[test]
    fn frame_regions_are_charged_per_copy_and_require_a_matching_source() {
        let text = text_rasterizer();
        let plan = script_plan("load('framebuffer',0,0,2,3); load('framebuffer',14,13,2,3)");
        let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
        assert!(matches!(
            rasterize_script_object(&output, (16, 16), &text, 0.),
            Err(ScriptRasterError::FrameBuffer(_))
        ));
        let mut capture = || {
            Ok(ScriptPixels {
                width: 16,
                height: 16,
                rgba: vec![20; 1024],
            })
        };
        let mut backdrop = ScriptFrameBuffer::new(&mut capture);
        let mut render = |limit, screen| {
            render_sequence(
                &output.draws,
                &output.buffer_ops,
                limit,
                screen,
                &text,
                0.,
                &mut backdrop,
            )
        };
        assert!(render(48, (16, 16)).is_ok());
        assert!(matches!(
            render(47, (16, 16)),
            Err(ScriptRasterError::BufferBudget)
        ));
        assert!(matches!(
            render(48, (17, 16)),
            Err(ScriptRasterError::InvalidDimensions)
        ));
    }

    #[test]
    fn sized_temp_canvas_is_cleared_cropped_and_presented_after_offscreen_draws() {
        let plan = script_plan(
            r#"
            setoption('drawtarget','tempbuffer',6,4); load('tempbuffer')
            assert(obj.w==6 and obj.h==4); local w,h=putpixel(); assert(w==6 and h==4)
            putpixel(3,2,0x00ff00,1); putpixel(4,2,0xff0000,1); draw()
            assert(not load('tempbuffer',5,0,2,2) and obj.w==0)
            assert(load('tempbuffer',2,1,2,2) and obj.w==2 and obj.h==2)
            setoption('drawtarget','tempbuffer',6,4)
        "#,
        );
        let text = text_rasterizer();
        let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
        assert_eq!(output.draws.len(), 2);
        let rendered = render_sequence(
            &output.draws,
            &output.buffer_ops,
            1024,
            (16, 16),
            &text,
            0.0,
            &mut ScriptFrameBuffer::default(),
        )
        .unwrap();
        assert!(
            rendered.buffers["tmp"]
                .as_ref()
                .unwrap()
                .data()
                .iter()
                .all(|&v| v == 0)
        );
        assert_eq!(rendered.canvas.pixel(8, 8).unwrap().green(), 255);
        assert_eq!(rendered.canvas.pixel(9, 8).unwrap().alpha(), 0);
        assert!(matches!(
            render_sequence(
                &output.draws,
                &output.buffer_ops,
                190,
                (16, 16),
                &text,
                0.0,
                &mut ScriptFrameBuffer::default()
            ),
            Err(ScriptRasterError::BufferBudget)
        ));
    }

    #[test]
    fn single_pixel_writes_survive_retry_without_repainting_earlier_draws() {
        let plan = script_plan(
            r#"
            load('figure','square',0xff0000,2); draw(-6,0)
            putpixel(2,2,0x00ff00,1); draw(-2,0); copybuffer('cache:g','obj')
            pixeloption('type','rgb'); putpixel(0,0,0,0,255,255)
            copypixel(2,2,0,0); draw(2,0)
            copybuffer('obj','cache:g'); draw(6,0)
        "#,
        );
        let text = text_rasterizer();
        let output = evaluate_script_layer(&plan, Default::default(), &text).unwrap();
        let frame = rasterize_script_object(&output, (16, 16), &text, 0.0).unwrap();
        assert_eq!(
            [2, 6, 10, 14].map(|x| pixel(&frame, x, 8)),
            [
                [255, 0, 0, 255],
                [0, 255, 0, 255],
                [0, 0, 255, 255],
                [0, 255, 0, 255]
            ]
        );
    }

    #[test]
    fn pixel_retry_snapshots_draws_and_transfers_in_order() {
        use freya_nle_core::exo::{ScriptDrawContext, evaluate_script_draw};
        let mut ctx = ScriptDrawContext {
            options: Default::default(),
            saving: false,
            camera: None,
            script_name: String::new(),
            base: None,
            module_dir: None,
            module_root: None,
            module_encoding: None,
            tracks: &[],
            checks: &[],
            param: None,
            dialog: None,
            pixels: None,
            frame: 0,
            totalframe: 1,
            fps: 30.0,
            screen: (40, 8),
            layer: 1,
            object_id: 1,
        };
        let body = r#"
            load('figure','circle',0xff0000,4)
            draw(-16,0)
            local d,w,h=getpixeldata()
            assert(w==8 and h==8)
            local i=(4*w+4)*4
            d[i+1]=0; d[i+2]=255; putpixeldata(d)
            draw(-8,0)
            copybuffer('cache:test','obj')
            d[i+2]=0; d[i+3]=255; putpixeldata(d)
            assert(getpixel(4,4)==255)
            drawpoly(-4,-4,0,4,-4,0,4,4,0,-4,4,0)
            copybuffer('obj','cache:test'); draw(8,0)
            load('figure','circle',0xffffff,4); draw(16,0)
        "#;
        let text = text_rasterizer();
        let budget = ScriptDrawBudget::default();
        let request = evaluate_script_draw(body, &ctx, &budget).unwrap_err();
        ctx.pixels = pixels_for_plan(&request, &text, 0.0, (40, 8));
        let output = evaluate_script_draw(body, &ctx, &budget).unwrap();
        let frame = rasterize_script_object(&output, (40, 8), &text, 0.0).unwrap();
        assert_eq!(
            [4, 12, 20, 28, 36].map(|x| pixel(&frame, x, 4)),
            [
                [255, 0, 0, 255],
                [0, 255, 0, 255],
                [0, 0, 255, 255],
                [0, 255, 0, 255],
                [255; 4]
            ]
        );
    }

    #[test]
    fn a_centred_figure_covers_the_screen_centre() {
        let output = output(vec![draw(
            Some(figure("円", 100.0, Some(0xff0000))),
            ScriptTransform {
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        )]);
        let frame = rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // The centre pixel is inside the circle; the corner is not.
        let center = pixel(&frame, 100, 100);
        assert_eq!((center[0], center[1], center[2]), (255, 0, 0));
        let corner = pixel(&frame, 5, 5);
        assert_eq!(corner[3], 0);
    }

    #[test]
    fn offsets_move_the_figure_in_screen_space() {
        let output = output(vec![draw(
            Some(figure("四角形", 50.0, Some(0xffffff))),
            ScriptTransform {
                ox: 60.0,
                oy: 40.0,
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        )]);
        let frame = rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // Screen centre plus (60, 40) = (160, 140); the square's half-extent is 50.
        assert!(pixel(&frame, 160, 140)[3] > 0);
        assert!(pixel(&frame, 160 - 60, 140)[3] == 0, "old centre is empty");
    }

    #[test]
    fn rotation_turns_a_rectangle_around_the_pivot() {
        let output = output(vec![draw(
            Some(ScriptResource::Figure {
                name: "四角形".into(),
                color: Some(0xffffff),
                size: 80.0,
                line: 0.0,
                round: false,
                // A wide rectangle, so the quarter turn actually swaps its extents.
                aspect: -0.5,
            }),
            ScriptTransform {
                rz: 90.0,
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        )]);
        let frame = rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // The figure is an axis-aligned square (ExEdit's own quad figure) with
        // half-diagonal 80, so half-extent 56.6, squeezed 1.5x vertically by its
        // aspect: 85 tall, 57 wide. Turned a quarter the squeeze rotates with it:
        // 57 tall, 85 wide.
        assert!(pixel(&frame, 100, 100 - 25)[3] > 0, "above centre");
        assert_eq!(pixel(&frame, 100 + 45, 100)[3], 0, "right of centre");
    }

    #[test]
    fn zoom_and_alpha_scale_the_figure() {
        let output = output(vec![draw(
            Some(figure("四角形", 50.0, Some(0xff0000))),
            ScriptTransform {
                zoom: 0.5,
                alpha: 0.5,
                ..ScriptTransform::default()
            },
        )]);
        let frame = rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // The square's half-extent is 35.4; half zoom makes it 17.7.
        assert!(pixel(&frame, 100, 100)[3] > 0 && pixel(&frame, 100, 100)[3] < 255);
        assert_eq!(pixel(&frame, 100, 100 - 25)[3], 0);
        assert!(pixel(&frame, 100, 100 - 12)[3] > 0);
    }

    #[test]
    fn figure_aspect_squeezes_the_resource_geometry() {
        let output = output(vec![draw(
            Some(ScriptResource::Figure {
                name: "四角形".into(),
                color: Some(0xffffff),
                size: 50.0,
                line: 0.0,
                round: false,
                aspect: 0.5,
            }),
            ScriptTransform {
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        )]);
        let frame = rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // The figure is a square (half-extent 50*cos45, about 35.4) squeezed
        // horizontally to half by its aspect: 35.4 tall, 17.7 wide.
        assert_eq!(pixel(&frame, 100 + 40, 100)[3], 0);
        assert!(
            pixel(&frame, 100, 100 + 30)[3] > 0,
            "inside the squeezed square"
        );
    }

    #[test]
    fn drawpoly_fills_a_flat_solid_trapezoid_once_in_either_winding() {
        let mut item = draw(
            Some(figure("四边形", 1.0, Some(0x00ff00))),
            ScriptTransform {
                ox: 2.0,
                alpha: 0.5,
                ..Default::default()
            },
        );
        let mut face = ScriptQuad {
            points: [
                [-8.0, -6.0, 0.0],
                [8.0, -6.0, 0.0],
                [3.0, 6.0, 0.0],
                [-3.0, 6.0, 0.0],
            ],
            uv: None,
        };
        let text = text_rasterizer();
        for blend in [ScriptBlend::Normal, ScriptBlend::AlphaAdd] {
            item.blend = blend;
            item.quad = Some(face);
            let frame =
                rasterize_script_object(&output(vec![item.clone()]), (24, 20), &text, 0.0).unwrap();
            for y in 4..16 {
                assert_eq!(pixel(&frame, 14, y), [0, 255, 0, 128]);
            }
            assert_eq!(pixel(&frame, 20, 5), [0, 255, 0, 128]);
            assert_eq!(pixel(&frame, 20, 14)[3], 0);
            face.points.reverse();
        }
        item.resource = Some(figure("circle", 1.0, None));
        assert!(matches!(
            rasterize_script_object(&output(vec![item.clone()]), (24, 20), &text, 0.0),
            Err(ScriptRasterError::UnsupportedQuad)
        ));
        item.resource = Some(figure("rectangle", 1.0, None));
        face.points.swap(0, 1);
        item.quad = Some(face);
        assert!(matches!(
            rasterize_script_object(&output(vec![item]), (24, 20), &text, 0.0),
            Err(ScriptRasterError::UnsupportedQuad)
        ));
    }

    #[test]
    fn culling_drops_the_counter_clockwise_face() {
        // `obj.drawpoly` documents clockwise vertex order as the front face.
        // With culling on only that order reaches the canvas.
        let quad = |reversed: bool| {
            let mut points = [
                [-60.0, -60.0, 0.0],
                [60.0, -60.0, 0.0],
                [60.0, 60.0, 0.0],
                [-60.0, 60.0, 0.0],
            ];
            if reversed {
                points.reverse();
            }
            let mut face = draw(
                Some(figure("四角形", 30.0, Some(0xffffff))),
                ScriptTransform {
                    alpha: 1.0,
                    ..ScriptTransform::default()
                },
            );
            face.quad = Some(ScriptQuad { points, uv: None });
            face
        };
        let ink = |face: ScriptDraw| {
            let frame =
                rasterize_script_object(&output(vec![face]), (200, 200), &text_rasterizer(), 0.0)
                    .unwrap();
            frame
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|pixel| pixel[3] > 0)
                .count()
        };
        let mut front = quad(false);
        assert!(
            ink(front.clone()) > 0,
            "a front face draws with culling off"
        );
        front.culling = true;
        assert!(ink(front) > 0, "a clockwise front face survives culling");
        let mut back = quad(true);
        assert!(
            ink(back.clone()) > 0,
            "the same face draws when culling is off"
        );
        back.culling = true;
        assert_eq!(ink(back), 0, "culling drops the counter-clockwise face");
    }

    #[test]
    fn antialias_off_leaves_hard_polygon_edges() {
        // A rotated square has a slanted edge. Smoothing tints the boundary
        // pixels, so clearing the flag leaves only fully inked or clear ones.
        let mut face = draw(
            Some(figure("四角形", 60.0, Some(0xffffff))),
            ScriptTransform {
                alpha: 1.0,
                rz: 30.0,
                ..ScriptTransform::default()
            },
        );
        let smooth = rasterize_script_object(
            &output(vec![face.clone()]),
            (200, 200),
            &text_rasterizer(),
            0.0,
        )
        .unwrap();
        face.antialias = false;
        let hard =
            rasterize_script_object(&output(vec![face]), (200, 200), &text_rasterizer(), 0.0)
                .unwrap();
        let partial = |frame: &freya_nle_media::VideoFrame| {
            frame
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|pixel| pixel[3] != 0 && pixel[3] != 255)
                .count()
        };
        assert!(partial(&smooth) > 0, "the smooth edge has tinted pixels");
        assert_eq!(partial(&hard), 0, "the hard edge is fully inked or clear");
    }

    #[test]
    fn drawpoly_maps_the_whole_resource_onto_the_quad() {
        let mut quad_draw = draw(
            Some(figure("円", 50.0, Some(0xff0000))),
            ScriptTransform {
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        );
        quad_draw.quad = Some(ScriptQuad {
            points: [
                [-40.0, -40.0, 0.0],
                [40.0, -40.0, 0.0],
                [40.0, 40.0, 0.0],
                [-40.0, 40.0, 0.0],
            ],
            uv: None,
        });
        let mut with_depth = quad_draw.clone();
        with_depth.quad.as_mut().unwrap().points[2][2] = 1.0;
        assert!(matches!(
            rasterize_script_object(
                &output(vec![with_depth]),
                (200, 200),
                &text_rasterizer(),
                0.0
            ),
            Err(ScriptRasterError::UnsupportedQuad)
        ));
        let output = output(vec![quad_draw]);
        let frame = rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // The 80x80 quad centred on screen: ink inside, none past its edge.
        assert!(pixel(&frame, 100, 100)[3] > 0);
        assert!(pixel(&frame, 100 + 30, 100)[3] > 0);
        assert_eq!(pixel(&frame, 100 + 45, 100)[3], 0);
        assert_eq!(pixel(&frame, 100, 100 - 45)[3], 0);
    }

    #[test]
    fn drawpoly_uv_selects_the_sub_rectangle() {
        let mut quad_draw = draw(
            Some(figure("四角形", 50.0, Some(0x00ff00))),
            ScriptTransform {
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        );
        // The resource is 100x100; the uv rect keeps only its left half (u 0..50).
        quad_draw.quad = Some(ScriptQuad {
            points: [
                [-40.0, -40.0, 0.0],
                [40.0, -40.0, 0.0],
                [40.0, 40.0, 0.0],
                [-40.0, 40.0, 0.0],
            ],
            uv: Some([0.0, 0.0, 50.0, 0.0, 50.0, 100.0, 0.0, 100.0]),
        });
        let output = output(vec![quad_draw]);
        let frame = rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // Half of a full square maps onto the whole quad: every interior point is
        // covered, because the sub-rect stretches.
        assert!(pixel(&frame, 100, 100)[3] > 0);
        assert!(pixel(&frame, 100 + 25, 100 + 25)[3] > 0);
        assert_eq!(pixel(&frame, 100 + 45, 100 + 45)[3], 0);
    }

    #[test]
    fn drawpoly_follows_the_draw_transform() {
        let mut quad_draw = draw(
            Some(figure("四角形", 50.0, Some(0xffffff))),
            ScriptTransform {
                ox: 30.0,
                zoom: 0.5,
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        );
        quad_draw.quad = Some(ScriptQuad {
            points: [
                [-50.0, -50.0, 0.0],
                [50.0, -50.0, 0.0],
                [50.0, 50.0, 0.0],
                [-50.0, 50.0, 0.0],
            ],
            uv: None,
        });
        let output = output(vec![quad_draw]);
        let frame = rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // Half scale around the position 30 px right of centre: ink at +30, none at +80.
        assert!(pixel(&frame, 130, 100)[3] > 0);
        assert_eq!(pixel(&frame, 180, 100)[3], 0);
    }

    #[test]
    fn virtual_buffer_draws_reach_the_frame_only_through_a_copy() {
        // Draw a figure into the virtual buffer, then copy it back as the object
        // image: the frame carries the content once, through the second draw.
        let mut buffer_draw = draw(
            Some(figure("円", 40.0, Some(0xff0000))),
            ScriptTransform {
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        );
        buffer_draw.target = ScriptDrawTarget::Temp;
        let mut frame_draw = draw(
            Some(freya_nle_core::exo::ScriptResource::Buffer { name: "tmp".into() }),
            ScriptTransform {
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        );
        frame_draw.target = ScriptDrawTarget::Frame;
        let output = ScriptDrawOutput {
            draws: vec![buffer_draw, frame_draw],
            buffer_ops: Vec::new(),
            ..output(Vec::new())
        };
        let frame = rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        assert!(pixel(&frame, 100, 100)[3] > 0);
        assert!(pixel(&frame, 100 + 20, 100)[3] > 0);
        assert_eq!(pixel(&frame, 100 + 45, 100)[3], 0);
    }

    #[test]
    fn named_caches_round_trip_through_transfers() {
        // A figure is drawn, transferred into a cache, and the cache becomes the
        // object image: the frame carries the cached copy.
        let figure_draw = draw(
            Some(figure("四角形", 30.0, Some(0x00ff00))),
            ScriptTransform {
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        );
        let cache_draw = draw(
            Some(freya_nle_core::exo::ScriptResource::Buffer {
                name: "cache:org".into(),
            }),
            ScriptTransform {
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        );
        let output = ScriptDrawOutput {
            draws: vec![figure_draw, cache_draw],
            buffer_ops: vec![freya_nle_core::exo::ScriptBufferOp {
                after_draw: 1,
                transfer: freya_nle_core::exo::ScriptBufferTransfer::BufferFromResource {
                    destination: "cache:org".into(),
                    resource: Some(figure("四角形", 30.0, Some(0x00ff00))),
                },
                font: ScriptFont::default(),
            }],
            ..output(Vec::new())
        };
        let frame = rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // The cache holds the 42x42 square (half-diagonal 30); the stamp centres it.
        assert!(pixel(&frame, 100, 100)[3] > 0);
        assert!(pixel(&frame, 100 + 15, 100)[3] > 0);
        assert_eq!(pixel(&frame, 100 + 25, 100)[3], 0);
    }

    #[test]
    fn an_image_resource_decodes_and_stamps_whole() {
        // A 4x4 red PNG in a temp directory: the stamp centres it on the canvas.
        let dir = std::env::temp_dir().join("freya-script-image-test");
        std::fs::create_dir_all(&dir).unwrap();
        let image = image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255]));
        let path = dir.join("dot.png");
        image.save(&path).expect("png encodes");
        std::fs::write(dir.join("bad.png"), b"not an image").unwrap();
        let ctx = freya_nle_core::exo::ScriptDrawContext {
            options: Default::default(),
            saving: false,
            camera: None,
            script_name: String::new(),
            base: None,
            module_dir: Some(&dir),
            module_root: None,
            module_encoding: None,
            tracks: &[],
            checks: &[],
            param: None,
            dialog: None,
            pixels: None,
            frame: 0,
            totalframe: 1,
            fps: 30.0,
            screen: (8, 8),
            layer: 1,
            object_id: 1,
        };
        let budget = ScriptDrawBudget::default().with_image_decoder(decode_script_image);
        let bad = ScriptResource::Image {
            path: dir.join("bad.png").to_string_lossy().as_ref().into(),
        };
        assert!(
            matches!(resource_pixmap(&bad,&text_rasterizer(),0.0,&ScriptFont::default(), MAX_BUFFER_BYTES),Err(ScriptRasterError::ImageDecode(path)) if path.ends_with("bad.png"))
        );
        let script = r#"
            assert(not load('image','bad.png'))
            assert(load('image','dot.png'))
            assert(obj.w==4 and obj.h==4 and getpixel(2,2)==0xff0000)
        "#;
        let output_image =
            freya_nle_core::exo::evaluate_script_draw(script, &ctx, &budget).unwrap();
        let frame =
            rasterize_script_object(&output_image, (8, 8), &text_rasterizer(), 0.0).unwrap();
        assert_eq!(pixel(&frame, 4, 4), [255, 0, 0, 255]);
        let mut image_draw = draw(
            Some(freya_nle_core::exo::ScriptResource::Image {
                path: path.to_string_lossy().as_ref().into(),
            }),
            ScriptTransform {
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        );
        image_draw.quad = Some(ScriptQuad {
            points: [
                [-8.0, -8.0, 0.0],
                [8.0, -8.0, 0.0],
                [8.0, 8.0, 0.0],
                [-8.0, 8.0, 0.0],
            ],
            uv: None,
        });
        let drawn = output(vec![image_draw]);
        let frame = rasterize_script_object(&drawn, (100, 100), &text_rasterizer(), 0.0).unwrap();
        // The 4x4 image stretches onto the 16x16 quad at the centre.
        assert!(pixel(&frame, 50, 50)[3] > 0);
        assert_eq!(pixel(&frame, 50 - 12, 50)[3], 0);
        // A missing image stamps nothing rather than failing the layer.
        let missing = draw(
            Some(freya_nle_core::exo::ScriptResource::Image {
                path: dir.join("absent.png").to_string_lossy().as_ref().into(),
            }),
            ScriptTransform::default(),
        );
        let empty = output(vec![missing]);
        let frame = rasterize_script_object(&empty, (100, 100), &text_rasterizer(), 0.0).unwrap();
        assert_eq!(pixel(&frame, 50, 50)[3], 0);
    }

    #[test]
    fn a_quad_without_a_resource_draws_nothing() {
        let mut quad_draw = draw(None, ScriptTransform::default());
        quad_draw.quad = Some(ScriptQuad {
            points: [
                [-50.0, -50.0, 0.0],
                [50.0, -50.0, 0.0],
                [50.0, 50.0, 0.0],
                [-50.0, 50.0, 0.0],
            ],
            uv: None,
        });
        let output = output(vec![quad_draw]);
        let frame = rasterize_script_object(&output, (100, 100), &text_rasterizer(), 0.0).unwrap();
        assert_eq!(pixel(&frame, 50, 50)[3], 0);
    }

    #[test]
    fn unknown_figure_names_and_vertical_text_fail_instead_of_gessing() {
        let unknown = output(vec![draw(
            Some(figure("純色", 50.0, None)),
            ScriptTransform::default(),
        )]);
        let error =
            rasterize_script_object(&unknown, (64, 64), &text_rasterizer(), 0.0).unwrap_err();
        assert!(matches!(error, ScriptRasterError::UnsupportedFigure(_)));

        let vertical = output(vec![draw(
            Some(ScriptResource::Text {
                text: "縦".into(),
                speed: 0.0,
                time: 0.0,
                align: 9,
            }),
            ScriptTransform::default(),
        )]);
        let error =
            rasterize_script_object(&vertical, (64, 64), &text_rasterizer(), 0.0).unwrap_err();
        assert_eq!(error, ScriptRasterError::UnsupportedText);
    }

    #[test]
    fn rejects_unbounded_canvases() {
        let output = output(Vec::new());
        let error = rasterize_script_object(&output, (0, 0), &text_rasterizer(), 0.0).unwrap_err();
        assert_eq!(error, ScriptRasterError::InvalidDimensions);
        let error = rasterize_script_object(&output, (16_384, 16_384), &text_rasterizer(), 0.0)
            .unwrap_err();
        assert_eq!(error, ScriptRasterError::InvalidDimensions);
    }

    #[test]
    fn tempbuffer_draws_do_not_reach_the_frame() {
        let mut temp = draw(
            Some(figure("円", 100.0, Some(0xffffff))),
            ScriptTransform::default(),
        );
        temp.target = ScriptDrawTarget::Temp;
        let output = output(vec![temp]);
        let frame = rasterize_script_object(&output, (100, 100), &text_rasterizer(), 0.0).unwrap();
        assert_eq!(pixel(&frame, 50, 50)[3], 0);
    }

    #[test]
    fn text_draws_land_centred_at_the_position() {
        let output = output(vec![draw(
            Some(ScriptResource::Text {
                text: "MM".into(),
                speed: 0.0,
                time: 0.0,
                align: 4,
            }),
            ScriptTransform {
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        )]);
        let frame = rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // Ink through the centred row, none at the far corner. The exact centre pixel
        // can fall between glyphs, so the whole centre row is the check.
        let centre_row_ink: usize = (0..frame.width)
            .map(|x| usize::from(pixel(&frame, x, 100)[3] > 0))
            .sum();
        assert!(centre_row_ink > 0, "no ink through the centre row");
        assert_eq!(pixel(&frame, 10, 10)[3], 0);
    }

    #[test]
    fn typed_text_shows_only_the_elapsed_characters() {
        let visible = output(vec![draw(
            Some(ScriptResource::Text {
                text: "MMMMMM".into(),
                speed: 2.0,
                time: 1.0,
                align: 4,
            }),
            ScriptTransform::default(),
        )]);
        let frame = rasterize_script_object(&visible, (400, 200), &text_rasterizer(), 0.0).unwrap();
        let partial_ink: usize = frame
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] > 0)
            .count();
        let full = output(vec![draw(
            Some(ScriptResource::Text {
                text: "MMMMMM".into(),
                speed: 0.0,
                time: 0.0,
                align: 4,
            }),
            ScriptTransform::default(),
        )]);
        let full_frame =
            rasterize_script_object(&full, (400, 200), &text_rasterizer(), 0.0).unwrap();
        let full_ink: usize = full_frame
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] > 0)
            .count();
        assert!(partial_ink > 0);
        assert!(partial_ink < full_ink, "{partial_ink} vs {full_ink}");
    }
}
