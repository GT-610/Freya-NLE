//! ExEdit's single-pixel fixed-point colour space. Each product is rounded
//! down separately (signed high word), including negative chroma terms.

pub(super) type Yc = [i16; 4];

#[derive(Clone, Copy)]
pub(super) enum Pixel {
    Rgba([u8; 4]),
    Yc(Yc),
}

impl Pixel {
    pub(super) fn packed(argb: u32) -> Self {
        let [a, r, g, b] = argb.to_be_bytes();
        Self::Rgba([r, g, b, a])
    }

    pub(super) fn yc(self) -> Yc {
        let [r, g, b, a] = match self {
            Self::Yc(yc) => return yc,
            Self::Rgba(bytes) => bytes.map(i32::from),
        };
        let [r, g, b] = [r, g, b].map(|v| v * 64 + 18);
        let component = |kr: i32, kg: i32, kb: i32, bias: i32| {
            (((r * kr) >> 16) + ((g * kg) >> 16) + ((b * kb) >> 16) + bias) as i16
        };
        [
            component(4918, 9655, 1875, -3),
            component(-2775, -5449, 8224, 1),
            component(8224, -6887, -1337, 1),
            (((a * 64 + 1) * 16448) >> 16) as i16,
        ]
    }

    pub(super) fn rgba(self) -> [u8; 4] {
        let [y, cb, cr, a] = match self {
            Self::Yc(yc) => yc.map(i32::from),
            Self::Rgba(rgba) => return rgba,
        };
        let byte = |v: i32| ((v + 3) >> 2).clamp(0, 255) as u8;
        let luma = (y * 16320) >> 16;
        [
            byte(luma + ((cr * 22881) >> 16)),
            byte(luma + ((cb * -5616) >> 16) + ((cr * -11655) >> 16)),
            byte(luma + ((cb * 28919) >> 16)),
            byte((a * 16320) >> 16),
        ]
    }
}
