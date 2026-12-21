//! Pixel layout conversions shared by the rasterizers.
//!
//! tiny-skia keeps canvases premultiplied, while the compositor and the GPU upload
//! expect straight RGBA. Text, shape and procedural rasters all unwrap alpha the
//! same way; keeping one copy means the rounding cannot drift between them.

/// Expand premultiplied RGBA into straight (unpremultiplied) RGBA.
///
/// Fully transparent pixels become zero rather than dividing by zero, and the
/// per-channel value rounds to nearest instead of truncating.
pub(crate) fn straight_alpha_rgba(premultiplied: &[u8]) -> Vec<u8> {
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
