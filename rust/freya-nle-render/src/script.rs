//! CPU rasterization of ExEdit custom-object script draws.
//!
//! [`rasterize_script_object`] takes the draw list an evaluation of one frame produced
//! and composes it into a frame-sized texture with straight RGBA. Scripts draw in
//! ExEdit's screen space — coordinates are pixels from the screen centre, `obj.ox`
//! moves right and `obj.oy` moves down — so the canvas is the scene size and the
//! compositor's layer transform (the object's own placement) positions the result.
//!
//! The resource set is the one the runtime can carry: built-in figures and text through
//! the shared [`TextRasterizer`]. Blend modes map to tiny-skia's; ExEdit's 減算 has no
//! tiny-skia equivalent and uses `Difference` as the nearest mode. Text alignment 9 and
//! above is vertical writing, which the shared text rasterizer does not carry, so a draw
//! asking for it fails with [`ScriptRasterError::UnsupportedText`] and the caller keeps
//! its fallback rather than drawing a horizontal guess.

use freya_nle_core::api::TextRenderPlan;
use freya_nle_core::api::ScriptRenderPlan;
use freya_nle_core::exo::{
    ScriptBlend, ScriptBufferOp, ScriptBufferTransfer, ScriptDraw, ScriptDrawBudget,
    ScriptDrawError, ScriptDrawOutput, ScriptDrawTarget, ScriptFont, ScriptQuad,
    ScriptResource, ScriptTransform,
};
use std::collections::BTreeMap;
use std::path::Path;
use freya_nle_media::VideoFrame;
use std::error::Error;
use std::f32::consts::PI;
use std::fmt::{Display, Formatter};
use tiny_skia::{
    BlendMode, FilterQuality, FillRule, Paint, PathBuilder, Pattern, Pixmap, Point,
    Rect, SpreadMode, Stroke, Transform,
};

use crate::text::TextRasterizer;

const MAX_RASTER_DIMENSION: f32 = 8_192.0;
/// One scene-sized canvas at 8K is already 256 MiB; refuse beyond that.
const MAX_CANVAS_PIXELS: u64 = 64 * 1024 * 1024;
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
    TextRaster(String),
    AllocationFailed,
}

impl Display for ScriptRasterError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidDimensions => {
                "script canvas dimensions are invalid or exceed the raster limit"
            }
            Self::UnsupportedFigure(_) => {
                "a script drew a figure the rasterizer does not carry"
            }
            Self::UnsupportedText => "a script drew vertical text, which is not rasterized",
            Self::TextRaster(_) => "a script's text could not be rasterized",
            Self::AllocationFailed => "the script canvas could not be allocated",
        })
    }
}

impl Error for ScriptRasterError {}


/// Renders one draw onto `canvas`, resolving buffer resources against `buffers`.
fn stamp_draw(
    canvas: &mut Pixmap,
    draw: &ScriptDraw,
    center: Point,
    text: &TextRasterizer,
    timestamp_seconds: f64,
    buffers: &BTreeMap<String, Pixmap>,
) -> Result<(), ScriptRasterError> {
    if draw.quad.is_some() {
        draw_quad(canvas, draw, center, text, timestamp_seconds, buffers)?;
        return Ok(());
    }
    match &draw.resource {
        Some(ScriptResource::Figure { .. }) => draw_figure(canvas, draw, center)?,
        Some(ScriptResource::Text { .. }) => {
            draw_text(canvas, draw, center, text, timestamp_seconds)?
        }
        Some(ScriptResource::Image { path }) => {
            // A missing or undecodable image is a script the report will name; a
            // decode failure surfaces as the layer's error.
            if let Ok(frame) = freya_nle_media::decode_image(Path::new(path)) {
                let source = text_pixmap(&frame);
                stamp_pixmap(canvas, draw, center, &source, None);
            }
        }
        // A buffer resource stamps whatever the named buffer holds; a missing buffer
        // has no pixels, and drawing it is a no-op the way an empty buffer is.
        Some(ScriptResource::Buffer { name }) => {
            if let Some(source) = buffers.get(name.as_str()) {
                let source = source.clone();
                stamp_pixmap(canvas, draw, center, &source, None);
            }
        }
        // A draw without a resource is the object's own content, which a custom
        // object does not have; the runtime only emits it for loaded resources.
        None => {}
    }
    Ok(())
}

/// Applies one buffer transfer: the named buffer takes the source content. An object
/// source renders into a buffer sized to the resource; a buffer source copies it.
fn apply_buffer_transfer(
    buffers: &mut BTreeMap<String, Pixmap>,
    op: &ScriptBufferOp,
    scene: (u32, u32),
    text: &TextRasterizer,
    timestamp_seconds: f64,
) {
    let ScriptBufferTransfer::BufferFromResource {
        destination,
        resource,
    } = &op.transfer;
    match resource {
        Some(ScriptResource::Buffer { name }) => {
            if name == destination {
                return;
            }
            match buffers.get(name) {
                Some(source) => {
                    let source = source.clone();
                    buffers.insert(destination.clone(), source);
                }
                // An unpopulated source is an empty buffer: the destination clears.
                None => {
                    if let Some(size) = buffers.get(destination).map(|buffer| (buffer.width(), buffer.height())) {
                        buffers.insert(destination.clone(), Pixmap::new(size.0, size.1).expect("positive dimensions"));
                    }
                }
            }
        }
        resource => {
            // A missing resource CLEARS the destination — the runtime's contract —
            // rather than silently keeping what was there.
            let Some((pixmap, _)) =
                resource_pixmap(resource.as_ref(), text, timestamp_seconds, scene, &op.font)
            else {
                if let Some(size) = buffers.get(destination).map(|buffer| (buffer.width(), buffer.height())) {
                    buffers.insert(destination.clone(), Pixmap::new(size.0, size.1).expect("positive dimensions"));
                }
                return;
            };
            buffers.insert(destination.clone(), pixmap);
        }
    }
}

/// Rasterizes a resource whole as a texture, the unit buffer transfers copy.
fn resource_pixmap(
    resource: Option<&ScriptResource>,
    text: &TextRasterizer,
    timestamp_seconds: f64,
    scene: (u32, u32),
    font: &ScriptFont,
) -> Option<(Pixmap, (u32, u32))> {
    match resource {
        Some(ScriptResource::Figure { .. }) => {
            let pixmap = figure_pixmap_resource(resource);
            Some((pixmap.clone(), (pixmap.width(), pixmap.height())))
        }
        Some(ScriptResource::Text { .. }) => {
            let draw = ScriptDraw {
                transform: ScriptTransform::default(),
                font: font.clone(),
                resource: resource.cloned(),
                quad: None,
                blend: ScriptBlend::Normal,
                target: ScriptDrawTarget::Frame,
            };
            let frame = text_frame(&draw, text, timestamp_seconds).ok()?;
            let pixmap = text_pixmap(&frame);
            Some((pixmap.clone(), (pixmap.width(), pixmap.height())))
        }
        Some(ScriptResource::Image { path }) => {
            let frame = freya_nle_media::decode_image(Path::new(path)).ok()?;
            let pixmap = text_pixmap(&frame);
            Some((pixmap, (frame.width, frame.height)))
        }
        // A buffer resource transfers whole elsewhere; a missing resource clears.
        _ => {
            let _ = scene;
            None
        }
    }
}

/// `figure_pixmap` for a resource reference.
fn figure_pixmap_resource(resource: Option<&ScriptResource>) -> Pixmap {
    let draw = ScriptDraw {
        transform: ScriptTransform::default(),
        font: ScriptFont::default(),
        resource: resource.cloned(),
        quad: None,
        blend: ScriptBlend::Normal,
        target: ScriptDrawTarget::Frame,
    };
    figure_pixmap(&draw)
}

/// Composes one evaluation's draws into a frame-sized texture.
///
/// `timestamp_seconds` only feeds animated text runs; script timing already happened in
/// the evaluation.
/// Evaluates a script layer once, rasterizing nothing.
///
/// `Ok(output)` means the draws are ready to rasterize. `Err(NeedsPixels)` means the
/// script wants to read its own image first: the caller rasterizes the object image
/// with [`pixels_for_plan`], retries the evaluation, and the pixel APIs serve.
pub fn evaluate_script_layer(
    plan: &ScriptRenderPlan,
    budget: &ScriptDrawBudget,
) -> Result<ScriptDrawOutput, ScriptDrawError> {
    plan.evaluate(budget)
}

/// The object image a pixel-reading script sees: its current resource, rasterized
/// whole at the resource's own size, in straight RGBA.
///
/// A resource that cannot rasterize yields no pixels, and the retry sees the same
/// `NeedsPixels` the first pass did — the layer reports the script's need rather
/// than drawing an empty guess.
pub fn pixels_for_plan(
    error: &ScriptDrawError,
    text: &TextRasterizer,
    timestamp_seconds: f64,
) -> Option<freya_nle_core::exo::ScriptPixels> {
    let ScriptDrawError::NeedsPixels { resource } = error else {
        return None;
    };
    let resource = resource.as_ref()?;
    let frame = resource_frame(resource, text, timestamp_seconds)?;
    if frame.width == 0 || frame.height == 0 || frame.rgba.len() % 4 != 0 {
        return None;
    }
    Some(freya_nle_core::exo::ScriptPixels {
        width: frame.width as i64,
        height: frame.height as i64,
        rgba: frame.rgba,
    })
}

/// Rasterizes one resource whole at its own size.
fn resource_frame(
    resource: &ScriptResource,
    text: &TextRasterizer,
    timestamp_seconds: f64,
) -> Option<VideoFrame> {
    match resource {
        ScriptResource::Figure { .. } => {
            let draw = ScriptDraw {
                transform: ScriptTransform::default(),
                font: ScriptFont::default(),
                resource: Some(resource.clone()),
                quad: None,
                blend: ScriptBlend::Normal,
                target: ScriptDrawTarget::Frame,
            };
            let pixmap = figure_pixmap(&draw);
            Some(VideoFrame {
                width: pixmap.width(),
                height: pixmap.height(),
                rgba: straight_alpha_rgba(pixmap.data()),
                timestamp_seconds,
            })
        }
        ScriptResource::Image { path } => freya_nle_media::decode_image(Path::new(path)).ok(),
        ScriptResource::Text { .. } => {
            let draw = ScriptDraw {
                transform: ScriptTransform::default(),
                font: ScriptFont::default(),
                resource: Some(resource.clone()),
                quad: None,
                blend: ScriptBlend::Normal,
                target: ScriptDrawTarget::Frame,
            };
            let frame = text_frame(&draw, text, timestamp_seconds).ok()?;
            Some(frame)
        }
        ScriptResource::Buffer { .. } => None,
    }
}

pub fn rasterize_script_object(
    output: &ScriptDrawOutput,
    screen: (u32, u32),
    text: &TextRasterizer,
    timestamp_seconds: f64,
) -> Result<VideoFrame, ScriptRasterError> {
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
    // The buffers a script draws into or copies: the virtual buffer under "tmp" and
    // named caches under "cache:…". The virtual buffer starts scene-sized; a cache
    // takes the size of whatever was first copied into it.
    let mut buffers: BTreeMap<String, Pixmap> = BTreeMap::new();
    let mut ops = output.buffer_ops.iter().peekable();
    for (index, draw) in output.draws.iter().enumerate() {
        while ops
            .peek()
            .is_some_and(|op| op.after_draw <= index)
        {
            let op = ops.next().expect("peeked");
            apply_buffer_transfer(&mut buffers, op, (width, height), text, timestamp_seconds);
        }
        // A draw aimed at the virtual buffer lands there, not on the frame.
        let target_buffer = match draw.target {
            ScriptDrawTarget::Frame => None,
            ScriptDrawTarget::Temp => Some("tmp".to_owned()),
        };
        if let Some(name) = &target_buffer {
            // The draw may read this same buffer (a self-composite to fade or
            // rescale it): stamping a clone reads the previous content and the
            // entry then lands the new one, which is the feedback ExEdit shows.
            let previous = buffers.get(name.as_str());
            let mut buffer = previous
                .cloned()
                .unwrap_or_else(|| Pixmap::new(width, height).expect("scene-sized buffer"));
            if previous.is_none() {
                // First touch: create it so a buffer-resource draw in this same
                // call sequence can still see it exists.
                buffers.insert(name.clone(), buffer.clone());
            }
            stamp_draw(&mut buffer, draw, center, text, timestamp_seconds, &buffers)?;
            buffers.insert(name.clone(), buffer);
            continue;
        }
        stamp_draw(&mut canvas, draw, center, text, timestamp_seconds, &buffers)?;
    }
    for op in ops {
        apply_buffer_transfer(&mut buffers, op, (width, height), text, timestamp_seconds);
    }
    Ok(VideoFrame {
        width,
        height,
        rgba: straight_alpha_rgba(canvas.data()),
        timestamp_seconds,
    })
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
        // pre_concat keeps each new matrix inner, so the mapping reads: place, move
        // to the pivot, scale the OBJECT, then rotate the scaled object — the order
        // the compositor and ExEdit's own D3D pipeline use, so an aspect-squeezed
        // shape rotates as a rigid body instead of squeezing in screen axes.
        .pre_concat(Transform::from_translate(
            transform.cx as f32,
            transform.cy as f32,
        ))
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
        // ExEdit's 減算 has no tiny-skia mode; Difference is the nearest neighbour.
        ScriptBlend::Subtract => BlendMode::Difference,
        ScriptBlend::Add => BlendMode::Plus,
        ScriptBlend::Multiply => BlendMode::Multiply,
        ScriptBlend::Screen => BlendMode::Screen,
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
        "背景" | "背景图" | "矩形" | "四角形" | "四边形" | "square" | "rectangle" => {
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

/// The pixmap variant: vertices are placed relative to a canvas centre.
fn append_vertices_centered(
    builder: &mut PathBuilder,
    vertices: &[(Point, Option<Point>)],
    scale_x: f32,
    scale_y: f32,
    center: Point,
) {
    let Some((first, _)) = vertices.first() else {
        return;
    };
    builder.move_to(
        center.x + first.x * scale_x,
        center.y + first.y * scale_y,
    );
    for (point, control) in &vertices[1..] {
        let (x, y) = (center.x + point.x * scale_x, center.y + point.y * scale_y);
        match control {
            Some(apex) => builder.quad_to(
                center.x + apex.x * scale_x,
                center.y + apex.y * scale_y,
                x,
                y,
            ),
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
        return Err(ScriptRasterError::UnsupportedFigure(name.clone()));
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
        anti_alias: true,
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
            anti_alias: true,
            blend_mode: blend_mode(draw.blend),
            ..Paint::default()
        };
        stroke_paint.set_color(color);
        canvas.stroke_path(&path, &stroke_paint, &stroke, transform, None);
    }
    Ok(())
}

/// Vertices of the figure in local coordinates, before the resource aspect.
fn figure_vertices(
    kind: FigureKind,
    radius: f32,
    round: bool,
) -> Vec<(Point, Option<Point>)> {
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

fn draw_text(
    canvas: &mut Pixmap,
    draw: &ScriptDraw,
    center: Point,
    text: &TextRasterizer,
    timestamp_seconds: f64,
) -> Result<(), ScriptRasterError> {
    let frame = text_frame(draw, text, timestamp_seconds)?;
    let source = text_pixmap(&frame);
    stamp_pixmap(canvas, draw, center, &source, None);
    Ok(())
}

/// A drawpoly: the current resource, rasterized once, mapped onto the quad through the
/// affine its three corners define. A parallelogram is exact; a general quad takes the
/// affine approximation and edge pixels pad the difference.
fn draw_quad(
    canvas: &mut Pixmap,
    draw: &ScriptDraw,
    center: Point,
    text: &TextRasterizer,
    timestamp_seconds: f64,
    buffers: &BTreeMap<String, Pixmap>,
) -> Result<(), ScriptRasterError> {
    let quad = draw.quad.expect("draw_quad requires a quad");
    let source = match &draw.resource {
        Some(ScriptResource::Figure { .. }) => figure_pixmap(draw),
        Some(ScriptResource::Text { .. }) => {
            let frame = text_frame(draw, text, timestamp_seconds)?;
            text_pixmap(&frame)
        }
        Some(ScriptResource::Buffer { name }) => match buffers.get(name) {
            // The clone keeps the borrow short when the quad's canvas is the same
            // buffer the pattern reads.
            Some(source) => source.clone(),
            None => return Ok(()),
        },
        Some(ScriptResource::Image { path }) => {
            // A missing image draws nothing in both paths — obj.draw's contract —
            // rather than failing the whole layer from one API form.
            let Ok(frame) = freya_nle_media::decode_image(Path::new(path)) else {
                return Ok(());
            };
            text_pixmap(&frame)
        }
        // A quad with no resource draws nothing, exactly as ExEdit shows for a
        // drawpoly with no image loaded.
        None => return Ok(()),
    };
    stamp_pixmap(canvas, draw, center, &source, Some(quad));
    Ok(())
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
    let content = if *speed > 0.0 {
        let characters = (*speed * time.max(0.0)).floor().max(0.0) as usize;
        content.chars().take(characters).collect::<String>()
    } else {
        content.clone()
    };
    let plan = text_plan(draw, &content);
    text.rasterize(&plan, timestamp_seconds)
        .map_err(|error| ScriptRasterError::TextRaster(error.to_string()))
}

/// Converts a rasterized frame into a premultiplied source pixmap.
fn text_pixmap(frame: &VideoFrame) -> Pixmap {
    Pixmap::from_vec(
        premultiplied_rgba(&frame.rgba),
        tiny_skia::IntSize::from_wh(frame.width, frame.height)
            .expect("frame dimensions are positive"),
    )
    .expect("frame dimensions are positive")
}

/// A figure resource rasterized whole, the texture a quad maps.
fn figure_pixmap(draw: &ScriptDraw) -> Pixmap {
    let Some(ScriptResource::Figure {
        name,
        color,
        size,
        line,
        round,
        aspect,
    }) = &draw.resource
    else {
        return Pixmap::new(1, 1).expect("positive dimensions");
    };
    let Some(kind) = figure_kind(name) else {
        return Pixmap::new(1, 1).expect("positive dimensions");
    };
    let aspect = aspect.clamp(-1.0, 1.0);
    let radius = (*size).max(0.0);
    let scale_x = (1.0 - aspect.max(0.0)) as f32;
    let scale_y = (1.0 + aspect.min(0.0)) as f32;
    let width = (radius * 2.0 * scale_x as f64).round().max(1.0) as u32;
    let height = (radius * 2.0 * scale_y as f64).round().max(1.0) as u32;
    let mut pixmap = Pixmap::new(width, height).unwrap_or_else(|| {
        Pixmap::new(1, 1).expect("positive dimensions")
    });
    let vertices = figure_vertices(kind, radius as f32, *round);
    let mut builder = PathBuilder::new();
    let center = Point::from_xy(width as f32 / 2.0, height as f32 / 2.0);
    append_vertices_centered(&mut builder, &vertices, scale_x, scale_y, center);
    if let Some(path) = builder.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(figure_color(*color, 1.0));
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        // The outline the direct draw path strokes carries into the texture too.
        if *line > 0.0 {
            let stroke = Stroke {
                width: (*line).max(0.0) as f32,
                ..Stroke::default()
            };
            let mut stroke_paint = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            stroke_paint.set_color(figure_color(*color, 1.0));
            pixmap.stroke_path(&path, &stroke_paint, &stroke, Transform::identity(), None);
        }
    }
    pixmap
}

/// Places a source pixmap either whole under the draw transform (no quad) or mapped
/// onto the quad through the affine its corners define.
fn stamp_pixmap(
    canvas: &mut Pixmap,
    draw: &ScriptDraw,
    center: Point,
    source: &Pixmap,
    quad: Option<ScriptQuad>,
) {
    let (source_width, source_height) = (source.width() as f32, source.height() as f32);
    if source_width <= 0.0 || source_height <= 0.0 {
        return;
    }
    let (pattern_transform, coverage) = match quad {
        None => (
            Transform::from_translate(-source_width / 2.0, -source_height / 2.0),
            None,
        ),
        Some(quad) => {
            let points: [Point; 4] = quad.points.each_ref().map(|point| {
                Point::from_xy(point[0] as f32, point[1] as f32)
            });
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
            if determinant.abs() < f32::EPSILON {
                return;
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
            let mut builder = PathBuilder::new();
            builder.move_to(points[0].x, points[0].y);
            for point in &points[1..] {
                builder.line_to(point.x, point.y);
            }
            builder.close();
            (
                Transform::from_row(a, b, c, d, e, f),
                builder.finish(),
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
        anti_alias: true,
        ..Paint::default()
    };
    let transform = draw_transform(draw, center);
    match coverage {
        None => {
            if let Some(rect) = Rect::from_xywh(
                -source_width / 2.0,
                -source_height / 2.0,
                source_width,
                source_height,
            ) {
                canvas.fill_rect(rect, &paint, transform, None);
            }
        }
        Some(path) => {
            canvas.fill_path(&path, &paint, FillRule::Winding, transform, None);
        }
    }
}

/// The shared text rasterizer's plan for one script text draw. The font fields map
/// straight from `obj.setfont`; decorations 1–6 (shadow and outline weights) are the
/// documented approximation of ExEdit's decorated text.
fn text_plan(draw: &ScriptDraw, content: &str) -> TextRenderPlan {
    let font = &draw.font;
    let color = rgb_color(font.color.unwrap_or(0xffffff));
    let (outline, shadow) = match font.deco {
        1 | 2 => (
            (false, 0.0, rgb_color(font.outline_color.unwrap_or(0x000000))),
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
    let alignment = match &draw.resource {
        Some(ScriptResource::Text { align, .. }) => match align % 3 {
            0 => freya_nle_core::api::TextAlignment::Left,
            2 => freya_nle_core::api::TextAlignment::Right,
            _ => freya_nle_core::api::TextAlignment::Center,
        },
        _ => freya_nle_core::api::TextAlignment::Center,
    };
    TextRenderPlan {
        content: content.to_owned(),
        runs: Vec::new(),
        runs_authoritative: false,
        font_family: font.name.clone(),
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

fn straight_alpha_rgba(premultiplied: &[u8]) -> Vec<u8> {
    let mut straight = premultiplied.to_vec();
    for pixel in straight.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha == 0 {
            pixel[..3].fill(0);
            continue;
        }
        for channel in &mut pixel[..3] {
            *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
    straight
}

#[cfg(test)]
mod tests {
    use super::*;
    use freya_nle_core::exo::{ScriptDraw, ScriptFont, ScriptQuad, ScriptResource, ScriptTransform};

    fn draw(resource: Option<ScriptResource>, transform: ScriptTransform) -> ScriptDraw {
        ScriptDraw {
            transform,
            font: ScriptFont::default(),
            resource,
            quad: None,
            blend: ScriptBlend::Normal,
            target: ScriptDrawTarget::Frame,
        }
    }

    fn figure(name: &str, size: f64, color: Option<i64>) -> ScriptResource {
        ScriptResource::Figure {
            name: name.to_owned(),
            color,
            size,
            line: 0.0,
            round: false,
            aspect: 0.0,
        }
    }

    fn output(draws: Vec<ScriptDraw>) -> ScriptDrawOutput {
        ScriptDrawOutput {
            draws,
            effects: Vec::new(),
            options: Vec::new(),
            buffer_ops: Vec::new(),
            pixel_writes: Vec::new(),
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
    fn a_centred_figure_covers_the_screen_centre() {
        let output = output(vec![draw(
            Some(figure("円", 100.0, Some(0xff0000))),
            ScriptTransform {
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        )]);
        let frame =
            rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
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
        let frame =
            rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // Screen centre plus (60, 40) = (160, 140); the square's half-extent is 50.
        assert!(pixel(&frame, 160, 140)[3] > 0);
        assert!(pixel(&frame, 160 - 60, 140)[3] == 0, "old centre is empty");
    }

    #[test]
    fn rotation_turns_a_rectangle_around_the_pivot() {
        let output = output(vec![draw(
            Some(ScriptResource::Figure {
                name: "四角形".to_owned(),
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
        let frame =
            rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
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
        let frame =
            rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // The square's half-extent is 35.4; half zoom makes it 17.7.
        assert!(pixel(&frame, 100, 100)[3] > 0 && pixel(&frame, 100, 100)[3] < 255);
        assert_eq!(pixel(&frame, 100, 100 - 25)[3], 0);
        assert!(pixel(&frame, 100, 100 - 12)[3] > 0);
    }

    #[test]
    fn figure_aspect_squeezes_the_resource_geometry() {
        let output = output(vec![draw(
            Some(ScriptResource::Figure {
                name: "四角形".to_owned(),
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
        let frame =
            rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
        // The figure is a square (half-extent 50*cos45, about 35.4) squeezed
        // horizontally to half by its aspect: 35.4 tall, 17.7 wide.
        assert_eq!(pixel(&frame, 100 + 40, 100)[3], 0);
        assert!(pixel(&frame, 100, 100 + 30)[3] > 0, "inside the squeezed square");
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
        let output = output(vec![quad_draw]);
        let frame =
            rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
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
        let frame =
            rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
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
        let frame =
            rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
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
            Some(freya_nle_core::exo::ScriptResource::Buffer {
                name: "tmp".to_owned(),
            }),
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
        let frame =
            rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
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
                name: "cache:org".to_owned(),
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
                    destination: "cache:org".to_owned(),
                    resource: Some(figure("四角形", 30.0, Some(0x00ff00))),
                },
                font: ScriptFont::default(),
            }],
            ..output(Vec::new())
        };
        let frame =
            rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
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
        let mut image_draw = draw(
            Some(freya_nle_core::exo::ScriptResource::Image {
                path: path.to_string_lossy().into_owned(),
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
        let frame =
            rasterize_script_object(&drawn, (100, 100), &text_rasterizer(), 0.0).unwrap();
        // The 4x4 image stretches onto the 16x16 quad at the centre.
        assert!(pixel(&frame, 50, 50)[3] > 0);
        assert_eq!(pixel(&frame, 50 - 12, 50)[3], 0);
        // A missing image stamps nothing rather than failing the layer.
        let missing = draw(
            Some(freya_nle_core::exo::ScriptResource::Image {
                path: dir.join("absent.png").to_string_lossy().into_owned(),
            }),
            ScriptTransform::default(),
        );
        let empty = output(vec![missing]);
        let frame =
            rasterize_script_object(&empty, (100, 100), &text_rasterizer(), 0.0).unwrap();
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
        let frame =
            rasterize_script_object(&output, (100, 100), &text_rasterizer(), 0.0).unwrap();
        assert_eq!(pixel(&frame, 50, 50)[3], 0);
    }

    #[test]
    fn unknown_figure_names_and_vertical_text_fail_instead_of_gessing() {
        let unknown = output(vec![draw(
            Some(figure("純色", 50.0, None)),
            ScriptTransform::default(),
        )]);
        let error = rasterize_script_object(&unknown, (64, 64), &text_rasterizer(), 0.0)
            .unwrap_err();
        assert!(matches!(error, ScriptRasterError::UnsupportedFigure(_)));

        let vertical = output(vec![draw(
            Some(ScriptResource::Text {
                text: "縦".to_owned(),
                speed: 0.0,
                time: 0.0,
                align: 9,
            }),
            ScriptTransform::default(),
        )]);
        let error = rasterize_script_object(&vertical, (64, 64), &text_rasterizer(), 0.0)
            .unwrap_err();
        assert_eq!(error, ScriptRasterError::UnsupportedText);
    }

    #[test]
    fn rejects_unbounded_canvases() {
        let output = output(Vec::new());
        let error = rasterize_script_object(&output, (0, 0), &text_rasterizer(), 0.0).unwrap_err();
        assert_eq!(error, ScriptRasterError::InvalidDimensions);
        let error =
            rasterize_script_object(&output, (16_384, 16_384), &text_rasterizer(), 0.0)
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
        let frame =
            rasterize_script_object(&output, (100, 100), &text_rasterizer(), 0.0).unwrap();
        assert_eq!(pixel(&frame, 50, 50)[3], 0);
    }

    #[test]
    fn text_draws_land_centred_at_the_position() {
        let output = output(vec![draw(
            Some(ScriptResource::Text {
                text: "MM".to_owned(),
                speed: 0.0,
                time: 0.0,
                align: 4,
            }),
            ScriptTransform {
                alpha: 1.0,
                ..ScriptTransform::default()
            },
        )]);
        let frame =
            rasterize_script_object(&output, (200, 200), &text_rasterizer(), 0.0).unwrap();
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
                text: "MMMMMM".to_owned(),
                speed: 2.0,
                time: 1.0,
                align: 4,
            }),
            ScriptTransform::default(),
        )]);
        let frame =
            rasterize_script_object(&visible, (400, 200), &text_rasterizer(), 0.0).unwrap();
        let partial_ink: usize = frame
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] > 0)
            .count();
        let full = output(vec![draw(
            Some(ScriptResource::Text {
                text: "MMMMMM".to_owned(),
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
