use crate::decode::{DecodedContent, DecodedScene, MediaPreview};
use freya_nle_core::exo::{MAX_SCRIPT_DIMENSION, ScriptPixels};
use freya_nle_media::VideoFrame;
use freya_nle_render::{
    CompositionLayer, CompositionMask, CompositionSize, CompositionSource, Compositor,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use wgpu;

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;

struct PendingReadback {
    width: u32,
    height: u32,
    padded_bytes_per_row: u32,
    unpadded_bytes_per_row: u32,
    required_capacity: u64,
    receiver: mpsc::Receiver<Result<(), String>>,
}

pub struct PreviewSurface {
    device: wgpu::Device,
    queue: wgpu::Queue,
    compositor: Compositor,
    texture: wgpu::Texture,
    readback_buffer: Option<wgpu::Buffer>,
    readback_capacity: u64,
    pending_readback: Option<PendingReadback>,
    nested_surfaces: HashMap<u64, SceneSurface>,
    /// Nested textures already rendered during the current compose call. A
    /// captured scene can be referenced more than once after capture sharing;
    /// render each instance once per generation.
    nested_rendered: HashMap<u64, Arc<wgpu::Texture>>,
    render_scale: f32,
    msaa_samples: Arc<AtomicU32>,
}

impl PreviewSurface {
    pub fn new(device: wgpu::Device, queue: wgpu::Queue) -> Self {
        let pixels = placeholder_pixels();
        let texture = create_texture(&device, &queue, WIDTH, HEIGHT, &pixels);
        Self {
            compositor: Compositor::new(&device, wgpu::TextureFormat::Rgba8Unorm),
            device,
            queue,
            texture,
            readback_buffer: None,
            readback_capacity: 0,
            pending_readback: None,
            nested_surfaces: HashMap::new(),
            nested_rendered: HashMap::new(),
            render_scale: 1.0,
            msaa_samples: Arc::new(AtomicU32::new(1)),
        }
    }

    pub fn set_render_scale(&mut self, render_scale: f32) -> bool {
        let render_scale = if render_scale.is_finite() {
            render_scale.clamp(0.25, 1.0)
        } else {
            1.0
        };
        if (self.render_scale - render_scale).abs() <= f32::EPSILON {
            return false;
        }
        self.render_scale = render_scale;
        true
    }

    pub fn set_msaa_samples(&mut self, msaa_samples: u32) -> bool {
        let msaa_samples = match msaa_samples {
            2 | 4 | 8 => msaa_samples,
            _ => 1,
        };
        if self.msaa_samples.swap(msaa_samples, Ordering::Relaxed) == msaa_samples {
            return false;
        }
        self.compositor = Compositor::new_with_sample_count(
            &self.device,
            wgpu::TextureFormat::Rgba8Unorm,
            msaa_samples,
        );
        self.nested_surfaces.clear();
        self.nested_rendered.clear();
        true
    }

    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    /// Use the preview device, but never read the displayed texture. The worker
    /// creates a separate full-resolution target only on the first actual read.
    pub fn media_preview(&self, wake: Arc<dyn Fn() + Send + Sync>) -> MediaPreview {
        let device = self.device.clone();
        let queue = self.queue.clone();
        let samples = Arc::clone(&self.msaa_samples);
        let mut surface = None;
        let mut stamp = 0u64;
        MediaPreview::with_capture(wake, move |scene, before| {
            let size = (scene.width, scene.height);
            let max = device
                .limits()
                .max_texture_dimension_2d
                .min(MAX_SCRIPT_DIMENSION as u32);
            if size.0 == 0 || size.1 == 0 || size.0.max(size.1) > max {
                return Err("invalid script frame dimensions".into());
            }
            let surface = surface.get_or_insert_with(|| Self::new(device.clone(), queue.clone()));
            surface.set_msaa_samples(samples.load(Ordering::Relaxed));
            stamp = stamp.wrapping_add(1);
            surface.compose_inner(scene, stamp, Some(before));
            Ok(ScriptPixels {
                width: size.0.into(),
                height: size.1.into(),
                rgba: surface.read_rgba()?,
            })
        })
    }

    pub fn compose(&mut self, scene: &DecodedScene, generation: u64) -> bool {
        self.compose_inner(scene, generation, None)
    }

    fn compose_inner(
        &mut self,
        scene: &DecodedScene,
        generation: u64,
        before: Option<i32>,
    ) -> bool {
        let logical_size = (scene.width.max(1), scene.height.max(1));
        let (width, height) = scaled_preview_size(logical_size, self.render_scale);
        let target_replaced = self.texture.width() != width || self.texture.height() != height;
        if target_replaced {
            self.replace_target(width, height);
        }
        let mut active_nested = HashSet::new();
        self.nested_rendered.clear();
        let prepared = self.prepare_layers(scene, generation, &mut active_nested, before);
        let layers = composition_layers(&prepared, generation);
        if before.is_some() {
            self.compositor.render_opaque_black(
                &self.device,
                &self.queue,
                &self.texture,
                logical_size,
                &layers,
                scene.camera.as_ref(),
            );
        } else {
            self.compositor.render_scaled(
                &self.device,
                &self.queue,
                &self.texture,
                CompositionSize {
                    physical: (width, height),
                    logical: logical_size,
                },
                &layers,
                scene.camera.as_ref(),
            );
        }
        self.nested_surfaces
            .retain(|key, _| active_nested.contains(key));
        target_replaced
    }

    /// Starts a GPU-to-CPU copy and returns immediately. Call
    /// [`Self::poll_read_rgba`] until it yields a frame.
    pub fn begin_read_rgba(&mut self) -> Result<(), String> {
        if self.pending_readback.is_some() {
            return Err("GPU readback is already in progress".to_owned());
        }
        let width = self.texture.width();
        let height = self.texture.height();
        let unpadded_bytes_per_row = width.saturating_mul(4);
        let alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded_bytes_per_row = unpadded_bytes_per_row.div_ceil(alignment) * alignment;
        let required_capacity = u64::from(padded_bytes_per_row) * u64::from(height);
        if self.readback_capacity < required_capacity {
            self.readback_buffer = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("freya-nle-preview-readback"),
                size: required_capacity,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            }));
            self.readback_capacity = required_capacity;
        }
        let buffer = self
            .readback_buffer
            .as_ref()
            .ok_or_else(|| "GPU readback buffer was not created".to_owned())?;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("freya-nle-preview-readback-encoder"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([encoder.finish()]);
        // Map exactly the rows just written: the buffer only grows, so after
        // a target-size reduction its full capacity holds stale trailing rows.
        let slice = buffer.slice(..required_capacity);
        let (sender, receiver) = mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result.map_err(|error| error.to_string()));
        });
        self.pending_readback = Some(PendingReadback {
            width,
            height,
            padded_bytes_per_row,
            unpadded_bytes_per_row,
            required_capacity,
            receiver,
        });
        Ok(())
    }

    /// Polls a readback started by [`Self::begin_read_rgba`] without blocking.
    pub fn poll_read_rgba(&mut self) -> Result<Option<Vec<u8>>, String> {
        let Some(pending) = self.pending_readback.as_ref() else {
            return Ok(None);
        };
        let _ = self.device.poll(wgpu::PollType::Poll);
        let status = pending.receiver.try_recv();
        match status {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.pending_readback = None;
                return Err(error);
            }
            Err(mpsc::TryRecvError::Empty) => return Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending_readback = None;
                return Err("GPU readback callback was dropped".to_owned());
            }
        }
        let pending = self
            .pending_readback
            .take()
            .ok_or_else(|| "GPU readback state disappeared".to_owned())?;
        let buffer = self
            .readback_buffer
            .as_ref()
            .ok_or_else(|| "GPU readback buffer was not created".to_owned())?;
        let slice = buffer.slice(..pending.required_capacity);
        let mapped = slice.get_mapped_range();
        let mut rgba = Vec::with_capacity(pending.width as usize * pending.height as usize * 4);
        for row in mapped.chunks_exact(pending.padded_bytes_per_row as usize) {
            rgba.extend_from_slice(&row[..pending.unpadded_bytes_per_row as usize]);
        }
        drop(mapped);
        buffer.unmap();
        Ok(Some(rgba))
    }

    pub fn discard_pending_readback(&mut self) {
        if self.pending_readback.take().is_some()
            && let Some(buffer) = &self.readback_buffer
        {
            buffer.unmap();
        }
    }

    pub fn read_rgba(&mut self) -> Result<Vec<u8>, String> {
        self.begin_read_rgba()?;
        loop {
            if let Some(rgba) = self.poll_read_rgba()? {
                return Ok(rgba);
            }
            self.device
                .poll(wgpu::PollType::wait_indefinitely())
                .map_err(|error| error.to_string())?;
        }
    }

    fn prepare_layers<'a>(
        &mut self,
        scene: &'a DecodedScene,
        generation: u64,
        active_nested: &mut HashSet<u64>,
        before: Option<i32>,
    ) -> Vec<PreparedLayer<'a>> {
        let mut group = 0;
        scene
            .layers
            .iter()
            .filter(|layer| before.is_none_or(|end| layer.timeline_layer < end))
            .map(|layer| {
                // A capture fences both sides. A later clip must not be
                // depth-sorted between a script and the pixels it sampled.
                let fence = u32::from(layer.reads_frame || layer.screen_space);
                let draw_group = group + fence;
                group = draw_group + fence;
                let source = match &layer.content {
                    DecodedContent::Frame(frame) => PreparedSource::Frame(frame.as_ref()),
                    DecodedContent::Scene(scene) => {
                        active_nested.insert(scene.instance_key);
                        PreparedSource::Texture {
                            texture: self.render_nested_scene(scene, generation, active_nested),
                            size: (scene.width.max(1), scene.height.max(1)),
                        }
                    }
                };
                PreparedLayer {
                    cache_key: layer.cache_key,
                    group: draw_group,
                    screen_space: layer.screen_space,
                    source,
                    mask: layer.mask.as_deref().map(|scene| {
                        active_nested.insert(scene.instance_key);
                        PreparedMask {
                            cache_key: scene.instance_key,
                            texture: self.render_nested_scene(scene, generation, active_nested),
                            size: (scene.width.max(1), scene.height.max(1)),
                        }
                    }),
                    timeline_layer: layer.timeline_layer,
                    transform: layer.transform,
                    blend_mode: layer.blend_mode,
                    crop: layer.crop,
                    effects: &layer.effects,
                }
            })
            .collect()
    }

    fn render_nested_scene(
        &mut self,
        scene: &DecodedScene,
        generation: u64,
        active_nested: &mut HashSet<u64>,
    ) -> Arc<wgpu::Texture> {
        if let Some(texture) = self.nested_rendered.get(&scene.instance_key) {
            return Arc::clone(texture);
        }
        let size = (scene.width.max(1), scene.height.max(1));
        let prepared = self.prepare_layers(scene, generation, active_nested, None);
        let layers = composition_layers(&prepared, generation);
        let msaa_samples = self.msaa_samples.load(Ordering::Relaxed);
        let surface = self
            .nested_surfaces
            .entry(scene.instance_key)
            .or_insert_with(|| SceneSurface::new(&self.device, &self.queue, size, msaa_samples));
        surface.ensure_size(&self.device, &self.queue, size);
        if scene.opaque_background {
            surface.compositor.render_opaque_black(
                &self.device,
                &self.queue,
                &surface.texture,
                size,
                &layers,
                scene.camera.as_ref(),
            );
        } else {
            surface.compositor.render_transparent(
                &self.device,
                &self.queue,
                &surface.texture,
                size,
                &layers,
                scene.camera.as_ref(),
            );
        }
        let texture = Arc::clone(&surface.texture);
        self.nested_rendered
            .insert(scene.instance_key, Arc::clone(&texture));
        texture
    }

    fn replace_target(&mut self, width: u32, height: u32) {
        let pixels = vec![0_u8; width as usize * height as usize * 4];
        self.texture = create_texture(&self.device, &self.queue, width, height, &pixels);
    }
}

fn scaled_preview_size(logical_size: (u32, u32), render_scale: f32) -> (u32, u32) {
    let render_scale = if render_scale.is_finite() {
        render_scale.clamp(0.25, 1.0)
    } else {
        1.0
    };
    (
        ((logical_size.0.max(1) as f32) * render_scale)
            .round()
            .max(1.0) as u32,
        ((logical_size.1.max(1) as f32) * render_scale)
            .round()
            .max(1.0) as u32,
    )
}

enum PreparedSource<'a> {
    Frame(&'a VideoFrame),
    Texture {
        texture: Arc<wgpu::Texture>,
        size: (u32, u32),
    },
}

struct PreparedLayer<'a> {
    cache_key: u64,
    group: u32,
    screen_space: bool,
    source: PreparedSource<'a>,
    mask: Option<PreparedMask>,
    timeline_layer: i32,
    transform: freya_nle_render::LayerTransform,
    blend_mode: freya_nle_render::BlendMode,
    crop: freya_nle_render::LayerCrop,
    effects: &'a [freya_nle_render::VisualEffect],
}

struct PreparedMask {
    cache_key: u64,
    texture: Arc<wgpu::Texture>,
    size: (u32, u32),
}

fn composition_layers<'a>(
    prepared: &'a [PreparedLayer<'a>],
    generation: u64,
) -> Vec<CompositionLayer<'a>> {
    prepared
        .iter()
        .map(|layer| CompositionLayer {
            cache_key: layer.cache_key,
            group: layer.group,
            screen_space: layer.screen_space,
            source: match &layer.source {
                PreparedSource::Frame(frame) => CompositionSource::Frame(frame),
                PreparedSource::Texture { texture, size } => CompositionSource::Texture {
                    texture,
                    size: *size,
                    stamp: generation,
                },
            },
            timeline_layer: layer.timeline_layer,
            transform: layer.transform,
            blend_mode: layer.blend_mode,
            crop: layer.crop,
            mask: layer.mask.as_ref().map(|mask| CompositionMask {
                cache_key: mask.cache_key,
                texture: &mask.texture,
                size: mask.size,
            }),
            effects: layer.effects,
        })
        .collect()
}

struct SceneSurface {
    compositor: Compositor,
    texture: Arc<wgpu::Texture>,
    size: (u32, u32),
}

impl SceneSurface {
    fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        size: (u32, u32),
        msaa_samples: u32,
    ) -> Self {
        let pixels = vec![0_u8; size.0 as usize * size.1 as usize * 4];
        Self {
            compositor: Compositor::new_with_sample_count(
                device,
                wgpu::TextureFormat::Rgba8Unorm,
                msaa_samples,
            ),
            texture: Arc::new(create_texture(device, queue, size.0, size.1, &pixels)),
            size,
        }
    }

    fn ensure_size(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, size: (u32, u32)) {
        if self.size == size {
            return;
        }
        let pixels = vec![0_u8; size.0 as usize * size.1 as usize * 4];
        self.texture = Arc::new(create_texture(device, queue, size.0, size.1, &pixels));
        self.size = size;
    }
}

fn create_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    width: u32,
    height: u32,
    pixels: &[u8],
) -> wgpu::Texture {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("freya-nle-preview"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    write_pixels(queue, &texture, width, height, pixels);
    texture
}

fn placeholder_pixels() -> Vec<u8> {
    let mut pixels = vec![0_u8; WIDTH as usize * HEIGHT as usize * 4];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let offset = ((y * WIDTH + x) * 4) as usize;
            let checker = u8::from((x / 40 + y / 40) % 2 == 0) * 8;
            pixels[offset] = 31_u8.saturating_add((x * 26 / WIDTH) as u8 + checker);
            pixels[offset + 1] = 36_u8.saturating_add((y * 34 / HEIGHT) as u8 + checker);
            pixels[offset + 2] = 48_u8.saturating_add(checker);
            pixels[offset + 3] = 255;
        }
    }
    pixels
}

fn write_pixels(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
    pixels: &[u8],
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_scale_preserves_aspect_and_qt_bounds() {
        assert_eq!(scaled_preview_size((1920, 1080), 1.0), (1920, 1080));
        assert_eq!(scaled_preview_size((1920, 1080), 0.75), (1440, 810));
        assert_eq!(scaled_preview_size((1920, 1080), 0.5), (960, 540));
        assert_eq!(scaled_preview_size((1920, 1080), 0.25), (480, 270));
        assert_eq!(scaled_preview_size((0, 0), f32::NAN), (1, 1));
    }
}
