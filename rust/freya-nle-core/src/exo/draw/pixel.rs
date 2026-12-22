//! ExEdit's single-pixel fixed-point colour space. Each product is rounded
//! down separately (signed high word), including negative chroma terms.

pub type Yc = [i16; 4];

/// Straight RGBA or classic signed YC with 12-bit alpha. Convert only at the
/// image boundary so intermediate filter passes retain signed chroma.
#[derive(Debug, Clone, Copy)]
pub enum Pixel {
    Rgba([u8; 4]),
    Yc(Yc),
}

impl Pixel {
    pub(super) fn packed(argb: u32) -> Self {
        let [a, r, g, b] = argb.to_be_bytes();
        Self::Rgba([r, g, b, a])
    }

    /// Pixel writes blend in signed YC, independently of the frame draw mode.
    pub(super) fn over(self, background: Self, mode: u8) -> Self {
        self.blend(background, mode, false)
    }

    pub(super) fn opaque(self) -> Self {
        match self {
            Self::Rgba([r, g, b, _]) => Self::Rgba([r, g, b, 255]),
            Self::Yc([y, b, r, _]) => Self::Yc([y, b, r, 4096]),
        }
    }

    pub(super) fn over_frame(self, background: Self, mode: u8) -> Self {
        self.blend(background.opaque(), mode, true)
    }

    fn blend(self, background: Self, mode: u8, frame: bool) -> Self {
        const ONE: i64 = 4096;
        let [y, cb, cr, a] = self.yc().map(i64::from);
        let [dy, dcb, dcr, da] = background.yc().map(i64::from);
        let src = [y, cb, cr];
        let dst = [dy, dcb, dcr];
        let color = match mode {
            0 | 8 | 9 => src,
            1 => {
                // Chroma falls off above twice reference white.
                let gain = (3 * ONE - dy - y).clamp(0, ONE);
                [
                    (dy + y).min(2 * ONE),
                    ((dcb + cb) * gain) >> 12,
                    ((dcr + cr) * gain) >> 12,
                ]
            }
            2 => {
                let gain = (1024 + dy - y).clamp(0, 1024);
                [
                    (dy - y).max(0),
                    ((dcb - cb) * gain) >> 10,
                    ((dcr - cr) * gain) >> 10,
                ]
            }
            3..=7 => blend_rgb(dst, src, mode, frame),
            _ => unreachable!("validated pixel blend"),
        };
        let a = a.clamp(0, ONE);
        let da = da.clamp(0, ONE);
        let alpha = ONE - (((ONE - da) * (ONE - a) + 2047) >> 12);
        let (back, front) = if da == 0 {
            (0, ONE)
        } else {
            ((ONE - a) * da / alpha, a * ONE / alpha)
        };
        let mut result = [0; 4];
        for i in 0..3 {
            result[i] = if (mode == 8 && i != 0) || (mode == 9 && i == 0) {
                dst[i] as i16
            } else {
                ((dst[i] * back + color[i] * front) >> 12) as i16
            };
        }
        result[3] = alpha as i16;
        Self::Yc(result)
    }

    /// Alpha conversion used by the classic YC pixel callbacks. This differs
    /// from rounding `alpha * 4096 / 255` on some intermediate coverages.
    pub fn alpha_yc(alpha: u8) -> i16 {
        (((i32::from(alpha) * 64 + 1) * 16448) >> 16) as i16
    }

    pub fn yc(self) -> Yc {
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
            Self::alpha_yc(a as u8),
        ]
    }

    pub fn rgba(self) -> [u8; 4] {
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

/// Only object multiply shifts by 12 on both conversions. The three-channel
/// frame callback uses the usual 14-bit scale, even for multiply.
fn blend_rgb(dst: [i64; 3], src: [i64; 3], mode: u8, frame: bool) -> [i64; 3] {
    let shift = if mode == 3 && !frame { 12 } else { 14 };
    let rgb = |[y, cb, cr]: [i64; 3]| {
        let luma = y << 14;
        [
            luma + 22970 * cr,
            luma - 5636 * cb - 11698 * cr,
            luma + 29032 * cb,
        ]
        .map(|v| v >> shift)
    };
    let dst = rgb(dst);
    let src = rgb(src);
    let [r, g, b] = std::array::from_fn(|i| {
        let (d, s) = (dst[i].max(0), src[i].max(0));
        match mode {
            3 => ((d * s) >> 12).min(8192),
            4 => s + d - ((d * s) >> 12),
            5 if d < 2048 => (d * s) >> 11,
            5 => 2 * (d + s) - 4096 - ((d * s) >> 11),
            6 => dst[i].max(src[i]),
            7 => dst[i].min(src[i]),
            _ => unreachable!(),
        }
    });
    [
        (4898 * r + 9617 * g + 1867 * b) >> shift,
        (-2768 * r - 5423 * g + 8192 * b) >> shift,
        (8192 * r - 6864 * g - 1327 * b) >> shift,
    ]
}

#[cfg(test)]
mod tests {
    use super::Pixel;

    #[test]
    fn modes_preserve_distinct_fixed_point_scales_and_alpha_weights() {
        let gray = |v| Pixel::Yc([v, 0, 0, 4096]);
        let modes = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        assert_eq!(
            modes.map(|m| gray(3072).over(gray(1024), m).yc()[0]),
            [3072, 4096, 0, 32764, 3327, 1535, 3071, 1023, 3072, 1024]
        );
        assert_eq!(gray(1024).over(gray(3072), 5).yc()[0], 2559);
        assert_eq!(gray(3072).over_frame(gray(1024), 3).yc(), [767, 0, 0, 4096]);
        assert_eq!(
            Pixel::Yc([1024, 80, -80, 4096])
                .over(Pixel::Yc([512, 0, 0, 4096]), 2)
                .yc(),
            [0, -40, 40, 4096]
        );
        assert_eq!(
            Pixel::Yc([2048, 0, 0, 2048])
                .over(Pixel::Yc([1024, 0, 0, 2048]), 0)
                .yc(),
            [1706, 0, 0, 3072]
        );
    }
}
