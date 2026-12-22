//! Named filters applied to the current script image. Lua uses display units,
//! not the fixed-point integers found in serialized trackbars.

use super::globals::lua_integer;
use super::mapping::{FilterMapping, filter_mapping};

// Script-only operations have no editable catalogue entry. Do not advertise
// them to the object-file importer as native filters.
const INVERT: FilterMapping = FilterMapping {
    effect_id: "aviutl_invert",
    aliases: &["反转", "翻转", "反転", "Invert"],
    tracks: &[],
    colors: &[],
    integers: &[],
    flags: &[
        (&["左右翻转", "左右反転"], "flipX"),
        (&["上下翻转", "上下反転"], "flipY"),
        (&["亮度反转", "亮度翻转", "輝度反転"], "luma"),
        (&["色相反转", "色相反転"], "chroma"),
        (&["透明度反转", "透明度反転"], "alpha"),
    ],
};

const RGB_SPLIT: FilterMapping = FilterMapping {
    effect_id: "aviutl_rgb_split",
    aliases: &["RGB分离", "色ずれ", "RGB split"],
    tracks: &[],
    colors: &[],
    integers: &[],
    flags: &[],
};

const ROTATION: FilterMapping = FilterMapping {
    effect_id: "aviutl_rotation",
    aliases: &["直角旋转", "ローテーション", "Rotation"],
    tracks: &[],
    colors: &[],
    integers: &[],
    flags: &[],
};

const BEVEL: FilterMapping = FilterMapping {
    effect_id: "aviutl_bevel",
    aliases: &["边缘斜面", "凸エッジ", "Bevel"],
    tracks: &[],
    colors: &[],
    integers: &[],
    flags: &[],
};

const MASK: FilterMapping = FilterMapping {
    effect_id: "aviutl_mask",
    aliases: &["遮罩", "マスク", "Mask"],
    tracks: &[],
    colors: &[],
    integers: &[],
    flags: &[
        (&["遮罩反转", "マスクの反転"], "invert"),
        (&["匹配源图像尺寸", "元のサイズに合わせる"], "fit"),
    ],
};

const EXPAND: FilterMapping = FilterMapping {
    effect_id: "aviutl_expand",
    aliases: &["区域扩展", "領域拡張", "Area expansion"],
    tracks: &[],
    colors: &[],
    integers: &[],
    flags: &[(&["填充", "塗りつぶし"], "fill")],
};

const RESIZE: FilterMapping = FilterMapping {
    effect_id: "aviutl_resize",
    aliases: &["尺寸调整", "リサイズ", "Resize"],
    tracks: &[],
    colors: &[],
    integers: &[],
    flags: &[
        (&["无插值", "无插补", "補間なし"], "nearest"),
        (&["顶点数指定尺寸", "ドット数でサイズ指定"], "pixels"),
    ],
};

pub(super) fn script_filter_mapping(name: &str) -> Option<&'static FilterMapping> {
    [
        &INVERT, &RGB_SPLIT, &RESIZE, &EXPAND, &ROTATION, &MASK, &BEVEL,
    ]
    .into_iter()
    .find(|mapping| mapping.aliases.contains(&name))
    .or_else(|| filter_mapping(name))
}

/// An unnamed, built-in figure mask. Unlike a loaded figure, `size` here
/// specifies the full diameter. Angles are hundredths of a degree, offsets
/// tenths of a pixel and aspect tenths of a percent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptMask {
    pub kind: u8,
    pub center: [i32; 2],
    pub angle: i32,
    pub size: u32,
    pub aspect: i32,
    pub blur: u32,
    pub invert: bool,
    pub fit: bool,
}

impl Default for ScriptMask {
    fn default() -> Self {
        Self {
            kind: 2,
            center: [0; 2],
            angle: 0,
            size: 100,
            aspect: 0,
            blur: 0,
            invert: false,
            fit: false,
        }
    }
}

impl ScriptMask {
    /// Classic rejects a collapsed axis before choosing the figure type.
    pub fn figure_size(self) -> [u32; 2] {
        let (h, w) = ScriptFilter::aspect_radii(self.size.min(4000), self.aspect);
        [w, h]
    }
}

/// Noise coordinates have eight fractional bits. `offset` already includes
/// the object's frame-relative travel but not the seed or image centre.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptNoise {
    pub kind: u8,
    pub luma: bool,
    pub seed: i32,
    pub offset: [i32; 3],
    pub step: [i32; 2],
    pub strength: i32,
    pub threshold: i32,
}

impl Default for ScriptNoise {
    fn default() -> Self {
        Self {
            kind: 0,
            luma: false,
            seed: 0,
            offset: [0; 3],
            step: [256; 2],
            strength: 4096,
            threshold: 0,
        }
    }
}

impl ScriptNoise {
    fn set(&mut self, name: &str, value: f64, frame: i32) -> bool {
        let travel = |low, scale| {
            let speed = (value.clamp(low, 800.0) * 10.0) as i32;
            (f64::from(speed.wrapping_mul(frame)) * scale) as i64 as i32
        };
        match name {
            "strength" => self.strength = (value.clamp(0.0, 200.0) * 10.0) as i32 * 4096 / 1000,
            "阈值" | "しきい値" | "threshold" => {
                self.threshold = ((value.clamp(0.0, 100.0) * 10.0) as i32 * 4096 / 1000).min(4095)
            }
            // The catalogue maps 速度X to speed. Y is independent in Lua.
            "speed" | "speedX" => self.offset[0] = travel(-400.0, 25.6),
            "速度Y" | "speedY" => self.offset[1] = travel(-400.0, 25.6),
            "演化速度" | "变化速度" | "変化速度" | "evolution" => {
                self.offset[2] = travel(0.0, 2.56)
            }
            "周期X" | "周期Y" | "periodX" | "periodY" => {
                self.step[usize::from(name.ends_with('Y'))] =
                    (value.clamp(0.0, 100.0) * 100.0) as i32 * 256 / 100
            }
            "type" if value.fract() == 0.0 && (0.0..=5.0).contains(&value) => {
                self.kind = value as u8
            }
            "mode" if value == 0.0 || value == 1.0 => self.luma = value == 1.0,
            "seed" => self.seed = value.round_ties_even() as i32,
            _ => return false,
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptRgbSplit {
    distance: u32,
    angle: f64,
    pub strength: f32,
    pub mode: u8,
}

impl ScriptRgbSplit {
    pub fn displacement(self) -> [i32; 2] {
        let (s, c) = self.angle.to_radians().sin_cos();
        [-s, c].map(|d| (d * f64::from(self.distance)).round() as i32)
    }

    /// Source offsets for R, G and B. The two mode groups differ only
    /// in how they normalize colours at translucent edges.
    pub fn offsets([x, y]: [i32; 2], mode: u8) -> [[i32; 2]; 3] {
        match mode % 3 {
            0 => [[x, y], [-x, -y], [0, 0]],
            1 => [[x, y], [0, 0], [-x, -y]],
            _ => [[0, 0], [x, y], [-x, -y]],
        }
    }
}

/// Object glow uses tenths of a percent for intensity and threshold, but
/// whole pixels for diffusion. The colour and its enable flag are independent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptGlow {
    pub intensity: u32,
    pub radius: u32,
    pub threshold: u32,
    pub speed: u32,
    pub color: u32,
    pub no_color: bool,
    pub fixed: bool,
}

impl Default for ScriptGlow {
    fn default() -> Self {
        Self {
            intensity: 1000,
            radius: 250,
            threshold: 800,
            speed: 0,
            color: 0xffffff,
            no_color: true,
            fixed: false,
        }
    }
}

impl ScriptGlow {
    fn set(&mut self, param: &str, value: f64) -> bool {
        let percent = || (value.clamp(0.0, 200.0) * 10.0) as u32;
        let integer = value.round_ties_even();
        match param {
            "intensity" | "強度" | "strength" => self.intensity = percent(),
            "threshold" | "閾値" => self.threshold = percent(),
            "radius" | "diffusion" | "扩散" | "扩散度" | "拡散度" => {
                self.radius = integer.clamp(10.0, 2000.0) as u32
            }
            "扩散速度" | "拡散速度" | "speed" => {
                self.speed = integer.clamp(0.0, 60.0) as u32
            }
            "固定大小" | "サイズ固定" | "fixed" => self.fixed = integer != 0.0,
            "color" => self.color = integer as i64 as u32 & 0xffffff,
            "no_color" => self.no_color = (integer as i64 & 1) != 0,
            // The colour picker is a button, not the packed RGB value.
            "光线颜色" | "光色" => (),
            _ => return false,
        }
        true
    }
}

/// The object filter extends each side along rays from an integer centre.
/// Keep the host screen dimensions here so layout and rasterization apply
/// the same limits even when the script overwrites obj.screen_w/h.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptRadialBlur {
    /// Tenths of a percent, 0..=750.
    pub strength: u32,
    pub center: [i32; 2],
    pub fixed: bool,
    pub screen: [u32; 2],
}

impl ScriptRadialBlur {
    /// Margins before and after the original image on each axis. Classic
    /// trims the larger margin first, breaking ties on the trailing side.
    pub fn margins(self, width: u32, height: u32) -> [(u32, u32); 2] {
        let max = super::MAX_SCRIPT_DIMENSION as u32;
        if self.fixed || width == 0 || height == 0 || width.max(height) > max {
            return [(0, 0); 2];
        }
        let strength = self.strength.min(750);
        let extend = |distance: i32| distance.max(0) as u32 * strength / (1000 - strength);
        std::array::from_fn(|axis| {
            let size = [width, height][axis];
            let c = (size / 2) as i32 + self.center[axis].clamp(-2000, 2000);
            let (before, after) = (extend(c), extend(size as i32 - c));
            let room = (max - size).min(size.saturating_add(self.screen[axis]));
            let before = before.min(room.div_ceil(2).max(room.saturating_sub(after)));
            (before, after.min(room - before))
        })
    }
}

/// Script gradients use offsets in pixels, not normalized catalogue positions.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ScriptGradient {
    pub center: [f32; 2],
    pub angle: f32,
    pub width: f32,
    pub strength: f32,
    pub colors: [u32; 2],
    pub disabled: [bool; 2],
    pub radial: bool,
    pub blend: u8,
}

impl ScriptGradient {
    /// Disabled endpoints fade the other tint into the existing image,
    /// rather than interpolating towards transparent black.
    pub fn stops(self) -> [[f32; 4]; 2] {
        [0, 1].map(|i| {
            let color = self.colors[if self.disabled[i] { 1 - i } else { i }];
            let [_, r, g, b] = color.to_be_bytes();
            [
                f32::from(r) / 255.0,
                f32::from(g) / 255.0,
                f32::from(b) / 255.0,
                if self.disabled[i] { 0.0 } else { self.strength },
            ]
        })
    }
}

/// ExEdit's five colour tracks are in tenths of a percent or degree.
/// The host computes the same fixed-point scales for the CPU and GPU paths.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptColorCorrection {
    brightness: i32,
    contrast: i32,
    hue: i32,
    lightness: i32,
    saturation: i32,
    saturate: bool,
}

impl ScriptColorCorrection {
    /// Y offset (12 fractional bits), Y and C scales (8 fractional bits),
    /// hue in 1/65536 turns, and the highlight/shadow roll-off switch.
    pub fn coefficients(self) -> [f32; 5] {
        let contrast = self.contrast.clamp(0, 2000) * 256 / 1000;
        let adjustment = contrast - 256;
        let offset =
            (self.brightness.clamp(0, 2000) * 4096 / 1000 - 4096) * contrast / 256 - 8 * adjustment;
        let scale =
            |track: i32| (track.clamp(0, 2000) * 256 / 1000 + adjustment).clamp(0, 512) as f32;
        [
            offset as f32,
            scale(self.lightness),
            scale(self.saturation),
            ((self.hue % 3600) * 65536 / 3600) as f32,
            f32::from(self.saturate),
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScriptFilter {
    /// Clockwise quarter turns, normalized to 0..=3.
    QuarterTurns(u8),
    Raster {
        width: u32,
        height: u32,
        /// Hundredths of a cycle per second, relative to the object start.
        speed: i32,
        time: f64,
        vertical: bool,
        random: bool,
    },
    Polar {
        /// Inner radius in pixels, scale in tenths of a percent, angle in
        /// tenths of a degree and spiral in hundredths of a turn.
        inner: u32,
        scale: u32,
        angle: i32,
        spiral: i32,
    },
    ImageLoop {
        count: [u32; 2],
        /// Source origin at the current frame, in whole pixels before wrapping.
        offset: [i32; 2],
    },
    Mirror {
        /// Reflection above, below, left or right, in that order.
        direction: u8,
        boundary: i32,
        /// Both tracks use tenths of a percent.
        transparency: u32,
        fade: u32,
        move_center: bool,
    },
    Expand {
        left: u32,
        top: u32,
        right: u32,
        bottom: u32,
        fill: bool,
    },
    Resize {
        /// Overall scale, X and Y in hundredths of a percent (or pixel).
        tracks: [u32; 3],
        pixels: bool,
        nearest: bool,
    },
    RgbSplit(ScriptRgbSplit),
    Glow(ScriptGlow),
    RadialBlur(ScriptRadialBlur),
    DirectionalBlur {
        radius: u32,
        angle: f32,
        fixed: bool,
    },
    LumaKey {
        threshold: i32,
        feather: u32,
        mode: u8,
    },
    ColorCorrection(ScriptColorCorrection),
    Gradient(ScriptGradient),
    Mask(ScriptMask),
    Noise(ScriptNoise),
    EdgeDetection {
        /// Gain and signed threshold in 12-bit units.
        gain: i32,
        threshold: i32,
        luma: bool,
        alpha: bool,
        color: u32,
    },
    Bevel {
        width: u32,
        /// Hundredths of a unit of relief, lit at tenths of a degree.
        height: u32,
        angle: i32,
    },
    Sharpen {
        /// Tenths of a percent, up to eight times the original detail.
        strength: u32,
        radius: u32,
    },
    Blur {
        radius: u32,
        aspect: i32,
        glow: u32,
        fixed: bool,
    },
    Border {
        radius: u32,
        blur: u32,
        color: u32,
    },
    BorderBlur {
        radius: u32,
        aspect: i32,
        /// Follow the alpha contour instead of the image rectangle.
        alpha: bool,
    },
    Monochrome {
        color: u32,
        strength: f32,
        preserve_luma: bool,
    },
    Clip {
        left: u32,
        top: u32,
        right: u32,
        bottom: u32,
    },
    Mosaic {
        size: u32,
        tile: bool,
    },
    Invert {
        flip_x: bool,
        flip_y: bool,
        luma: bool,
        chroma: bool,
        alpha: bool,
    },
    DiagonalClip {
        center: [f32; 2],
        angle: f32,
        width: f32,
        blur: f32,
    },
}

impl ScriptFilter {
    /// Filters that read or rewrite the object's own pixels.
    ///
    /// Neither a screen-space pass nor an animation prefix can run them: the host
    /// rasterizes the object first, so a script that asks for one is resumed through
    /// the pixel retry, and the animation planner rejects it outright. Both lists
    /// have to stay identical, which is why they share this one predicate.
    pub(crate) fn needs_object_pixels(&self) -> bool {
        // Spelled out rather than `matches!` so a new filter has to be classified
        // here, where both the draw host and the animation planner read it.
        match self {
            Self::Clip { .. }
            | Self::Mask(_)
            | Self::Noise(_)
            | Self::EdgeDetection { .. }
            | Self::Bevel { .. }
            | Self::Sharpen { .. }
            | Self::Border { .. }
            | Self::BorderBlur { .. }
            | Self::Polar { .. }
            | Self::Glow(_)
            | Self::RadialBlur(_)
            | Self::Raster { .. }
            | Self::Resize { .. }
            | Self::Expand { .. }
            | Self::ImageLoop { .. }
            | Self::Mirror { .. }
            | Self::QuarterTurns(_) => true,
            Self::RgbSplit(_)
            | Self::DirectionalBlur { .. }
            | Self::LumaKey { .. }
            | Self::ColorCorrection(_)
            | Self::Gradient(_)
            | Self::Blur { .. }
            | Self::Monochrome { .. }
            | Self::Mosaic { .. }
            | Self::Invert { .. }
            | Self::DiagonalClip { .. } => false,
        }
    }

    pub(super) fn new(id: &str, time: f64, screen: [u32; 2]) -> Option<Self> {
        Some(match id {
            "aviutl_rotation" => Self::QuarterTurns(0),
            "aviutl_mask" => Self::Mask(ScriptMask::default()),
            "edge_detection" => Self::EdgeDetection {
                gain: 4096,
                threshold: 0,
                luma: true,
                alpha: false,
                color: 0xffffff,
            },
            "aviutl_bevel" => Self::Bevel {
                width: 4,
                height: 100,
                angle: -450,
            },
            "noise" => Self::Noise(ScriptNoise::default()),
            "sharpen" => Self::Sharpen {
                strength: 500,
                radius: 5,
            },
            "raster" => Self::Raster {
                width: 100,
                height: 100,
                speed: 100,
                time,
                vertical: false,
                random: false,
            },
            "polar_transform" => Self::Polar {
                inner: 0,
                scale: 1000,
                angle: 0,
                spiral: 0,
            },
            "image_loop" => Self::ImageLoop {
                count: [1, 1],
                offset: [0, 0],
            },
            "mirror" => Self::Mirror {
                direction: 1,
                boundary: 0,
                transparency: 0,
                fade: 0,
                move_center: false,
            },
            "aviutl_expand" => Self::Expand {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
                fill: false,
            },
            "aviutl_resize" => Self::Resize {
                tracks: [10_000; 3],
                pixels: false,
                nearest: false,
            },
            "aviutl_rgb_split" => Self::RgbSplit(ScriptRgbSplit {
                distance: 5,
                angle: 0.0,
                strength: 1.0,
                mode: 0,
            }),
            "directional_blur" => Self::DirectionalBlur {
                radius: 20,
                angle: 50.0,
                fixed: false,
            },
            // Classic 発光/发光 is the thresholded diffusion filter above.
            // グロー/辉光 is a different filter (blur, shape, light only) and is
            // not represented by this variant.
            "emission" => Self::Glow(ScriptGlow::default()),
            "radial_blur" => Self::RadialBlur(ScriptRadialBlur {
                strength: 200,
                center: [0; 2],
                fixed: false,
                screen,
            }),
            "luminance_key" => Self::LumaKey {
                threshold: 2048,
                feather: 512,
                mode: 0,
            },
            "color_correction" => Self::ColorCorrection(ScriptColorCorrection {
                brightness: 1000,
                contrast: 1000,
                hue: 0,
                lightness: 1000,
                saturation: 1000,
                saturate: false,
            }),
            "gradient" => Self::Gradient(ScriptGradient {
                center: [0.0; 2],
                angle: 0.0,
                width: 100.0,
                strength: 1.0,
                colors: [0, 0xffffff],
                disabled: [false; 2],
                radial: false,
                blend: 0,
            }),
            "blur" => Self::Blur {
                radius: 5,
                aspect: 0,
                glow: 0,
                fixed: false,
            },
            "border" => Self::Border {
                radius: 3,
                blur: 10,
                color: 0,
            },
            "border_blur" => Self::BorderBlur {
                radius: 5,
                aspect: 0,
                alpha: false,
            },
            "monochrome" => Self::Monochrome {
                color: 0xffffff,
                strength: 1.0,
                preserve_luma: true,
            },
            "clipping" => Self::Clip {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            "mosaic" => Self::Mosaic {
                size: 12,
                tile: false,
            },
            "aviutl_invert" => Self::Invert {
                flip_x: false,
                flip_y: false,
                luma: false,
                chroma: false,
                alpha: false,
            },
            "diagonal_clipping" => Self::DiagonalClip {
                center: [0.0; 2],
                angle: 0.0,
                width: 0.0,
                blur: 1.0,
            },
            _ => return None,
        })
    }

    pub(super) fn set(
        &mut self,
        mapping: &FilterMapping,
        key: &str,
        value: f64,
        frame: i32,
    ) -> bool {
        let param = mapping
            .tracks
            .iter()
            .find(|t| t.keys.contains(&key))
            .map(|t| t.param)
            .or_else(|| {
                mapping
                    .colors
                    .iter()
                    .find(|c| c.keys.contains(&key))
                    .map(|c| c.param)
            })
            .or_else(|| {
                mapping
                    .flags
                    .iter()
                    .find(|(keys, _)| keys.contains(&key))
                    .map(|(_, name)| *name)
            })
            .unwrap_or(key);
        // Only accept non-finite parameters on tracks whose classic integer
        // conversions are modelled below, never on flags or unrelated filters.
        if !(value as f32).is_finite()
            && !matches!(self, Self::DiagonalClip { .. })
            && !matches!((&*self, param), (Self::Mosaic { .. }, "size"))
        {
            return false;
        }
        match (self, param) {
            (Self::QuarterTurns(turns), "90度旋转" | "90度回転" | "turns") => {
                *turns = (value.clamp(-4.0, 4.0) as i8).rem_euclid(4) as u8;
            }
            (Self::Noise(n), name) => return n.set(name, value, frame),
            (Self::Glow(g), name) => return g.set(name, value),
            (Self::EdgeDetection { gain, .. }, "strength") => {
                *gain = (value.clamp(0.0, 1000.0) * 10.0) as i32 * 4096 / 1000
            }
            (Self::EdgeDetection { threshold, .. }, "threshold" | "阀值" | "閾値") => {
                *threshold = (value.clamp(-100.0, 100.0) * 100.0) as i32 * 4096 / 10000
            }
            (Self::EdgeDetection { luma, .. }, "luminanceEdge" | "輝度エッジを抽出") => {
                *luma = value.round_ties_even() != 0.0
            }
            (Self::EdgeDetection { alpha, .. }, "alphaEdge" | "透明度エッジを抽出") => {
                *alpha = value.round_ties_even() != 0.0
            }
            (Self::EdgeDetection { color, .. }, "color") => *color = value as i64 as u32 & 0xffffff,
            (Self::Bevel { width, .. }, "宽" | "幅" | "width") => {
                *width = value.round_ties_even().clamp(0.0, 100.0) as u32
            }
            (Self::Bevel { height, .. }, "高度" | "高さ" | "height") => {
                *height = (value.clamp(0.0, 3.0) * 100.0) as u32
            }
            (Self::Bevel { angle, .. }, "角度" | "angle") => {
                *angle = (value.clamp(-360.0, 360.0) * 10.0) as i32
            }
            (Self::Sharpen { strength, .. }, "strength") => {
                *strength = (value.clamp(0.0, 800.0) * 10.0) as u32
            }
            (Self::Sharpen { radius, .. }, "range") => {
                *radius = value.round_ties_even().clamp(0.0, 100.0) as u32
            }
            (Self::Mask(m), name) => match name {
                "type" if value.fract() == 0.0 && (0.0..=7.0).contains(&value) => {
                    m.kind = value as u8
                }
                "X" | "Y" => {
                    m.center[usize::from(name == "Y")] =
                        (value.clamp(-4000.0, 4000.0) * 10.0) as i32
                }
                "旋转" | "回転" | "rotation" => {
                    m.angle = (value.clamp(-3600.0, 3600.0) * 100.0) as i32
                }
                "大小" | "サイズ" | "size" => {
                    m.size = value.round_ties_even().clamp(0.0, 4000.0) as u32
                }
                "长宽比" | "横纵比" | "縦横比" | "aspect" => {
                    m.aspect = (value.clamp(-100.0, 100.0) * 10.0) as i32
                }
                "模糊" | "ぼかし" | "blur" => {
                    m.blur = value.round_ties_even().clamp(0.0, 1000.0) as u32
                }
                "invert" => m.invert = value.round_ties_even() != 0.0,
                "fit" => m.fit = value.round_ties_even() != 0.0,
                // Playback mode affects only named scene masks, not built-ins.
                "mode" if (0.0..=3.0).contains(&value) => (),
                _ => return false,
            },
            (Self::Raster { width: size, .. }, "width")
            | (Self::Raster { height: size, .. }, "height") => {
                *size = value.round_ties_even().clamp(0.0, 2000.0) as u32;
            }
            (Self::Raster { speed, .. }, "speed") => {
                *speed = (value.clamp(-40.0, 40.0) * 100.0) as i32;
            }
            (Self::Raster { vertical, .. }, "垂直光栅" | "縦ラスター" | "vertical") => {
                *vertical = value != 0.0;
            }
            (Self::Raster { random, .. }, "随机振幅" | "ランダム振幅" | "random") => {
                *random = value != 0.0;
            }
            (Self::Polar { inner, .. }, "centerX" | "中心点" | "inner") => {
                *inner = value.round_ties_even().clamp(0.0, 2000.0) as u32;
            }
            (Self::Polar { scale, .. }, "scale") => {
                *scale = (value.clamp(100.0, 800.0) * 10.0) as u32;
            }
            (Self::Polar { angle, .. }, "angleOffset" | "angle") => {
                *angle = (value.clamp(-3600.0, 3600.0) * 10.0) as i32;
            }
            (Self::Polar { spiral, .. }, "漩涡" | "螺旋" | "渦巻き" | "spiral") => {
                *spiral = (value.clamp(-8.0, 8.0) * 100.0) as i32;
            }
            (Self::ImageLoop { count, .. }, "countX" | "countY") => {
                count[usize::from(param == "countY")] = value.clamp(1.0, 400.0) as u32;
            }
            (Self::ImageLoop { offset, .. }, "intervalX" | "intervalY" | "speedX" | "speedY") => {
                // Classic accumulates tenths over frames before truncating, even
                // for negative speeds. The 32-bit multiply wraps on long clips.
                let speed = (value.clamp(-1000.0, 1000.0) * 10.0) as i32;
                offset[usize::from(param.ends_with('Y'))] = speed.wrapping_mul(frame) / 10;
            }
            // Independent copies run the downstream stack once per tile, not
            // once on the combined texture. Do not approximate that as a loop.
            (Self::ImageLoop { .. }, "物件独立" | "個別オブジェクト" | "independent") =>
            {
                return value == 0.0;
            }
            (Self::Mirror { direction, .. }, "type")
                if value.fract() == 0.0 && (0.0..=3.0).contains(&value) =>
            {
                *direction = value as u8;
            }
            (Self::Mirror { boundary, .. }, "界限调整" | "境界調整" | "boundary") => {
                *boundary = value.clamp(-2000.0, 2000.0) as i32;
            }
            (Self::Mirror { transparency, .. }, "transparency") => {
                *transparency = (value.clamp(0.0, 100.0) * 10.0) as u32;
            }
            (Self::Mirror { fade, .. }, "decay" | "減衰" | "fade") => {
                *fade = (value.clamp(0.0, 500.0) * 10.0) as u32;
            }
            (
                Self::Mirror { move_center, .. },
                "中心点实时变化" | "中心の位置を変更" | "moveCenter",
            ) => {
                *move_center = value != 0.0;
            }
            (Self::Expand { left, .. }, "左" | "left") => *left = (value as u32).min(4000),
            (Self::Expand { top, .. }, "上" | "top") => *top = (value as u32).min(4000),
            (Self::Expand { right, .. }, "右" | "right") => *right = (value as u32).min(4000),
            (Self::Expand { bottom, .. }, "下" | "bottom") => *bottom = (value as u32).min(4000),
            (Self::Expand { fill, .. }, "fill") => *fill = value != 0.0,
            (Self::Resize { tracks, .. }, "缩放率" | "拡大率" | "scale" | "X" | "Y") => {
                let i = match param {
                    "X" => 1,
                    "Y" => 2,
                    _ => 0,
                };
                tracks[i] = (value.clamp(0.0, 5000.0) * 100.0).round() as u32;
            }
            (Self::Resize { pixels, .. }, "pixels") => *pixels = value != 0.0,
            (Self::Resize { nearest, .. }, "nearest") => *nearest = value != 0.0,
            (Self::RgbSplit(s), "偏移度" | "偏移量" | "ずれ幅" | "offset") => {
                s.distance = value.clamp(0.0, 2000.0) as u32
            }
            (Self::RgbSplit(s), "角度" | "angle") => {
                s.angle = (value.clamp(-3600.0, 3600.0) * 10.0).round() / 10.0
            }
            (Self::RgbSplit(s), "强度" | "強さ" | "strength") => {
                s.strength = ((value.clamp(0.0, 100.0) as u32 * 4096) / 100) as f32 / 4096.0
            }
            (Self::RgbSplit(s), "type") if value.fract() == 0.0 && (0.0..=5.0).contains(&value) => {
                s.mode = value as u8
            }
            (Self::DirectionalBlur { radius, .. }, "length") => {
                *radius = value.clamp(0.0, 500.0) as u32
            }
            (Self::DirectionalBlur { angle, .. }, "angle") => {
                *angle = ((value.clamp(-3600.0, 3600.0) * 10.0).round() / 10.0) as f32
            }
            (Self::RadialBlur(r), "strength" | "range") => {
                r.strength = (value.clamp(0.0, 75.0) * 10.0) as u32
            }
            (Self::RadialBlur(r), "x" | "y") => {
                r.center[usize::from(param == "y")] =
                    value.round_ties_even().clamp(-2000.0, 2000.0) as i32
            }
            (Self::RadialBlur(r), "固定大小" | "サイズ固定" | "fixed") => {
                r.fixed = value.round_ties_even() != 0.0
            }
            (Self::LumaKey { threshold, .. }, "threshold") => {
                *threshold = value.clamp(-4096.0, 8192.0) as i32
            }
            (Self::LumaKey { feather, .. }, "blend" | "blur") => {
                *feather = value.clamp(0.0, 4096.0) as u32
            }
            (Self::LumaKey { mode, .. }, "type")
                if value.fract() == 0.0 && (0.0..=3.0).contains(&value) =>
            {
                *mode = value as u8
            }
            (Self::ColorCorrection(c), name) => {
                let track = (value.clamp(0.0, 200.0) * 10.0).round() as i32;
                match name {
                    "brightness" => c.brightness = track,
                    "contrast" => c.contrast = track,
                    "lightness" => c.lightness = track,
                    "saturation" => c.saturation = track,
                    "hue" => c.hue = (value.clamp(-3600.0, 3600.0) * 10.0).round() as i32,
                    "饱和化" | "飽和する" | "saturate" => c.saturate = value != 0.0,
                    _ => return false,
                }
            }
            (Self::Gradient(g), "centerX") => g.center[0] = value as f32,
            (Self::Gradient(g), "centerY") => g.center[1] = value as f32,
            (Self::Gradient(g), "angle") => g.angle = (value % 360.0) as f32,
            (Self::Gradient(g), "width") => g.width = value.max(0.0) as f32,
            (Self::Gradient(g), "strength") => {
                g.strength = (value.clamp(0.0, 100.0) / 100.0) as f32
            }
            (Self::Gradient(g), "color" | "color2") => {
                g.colors[usize::from(param == "color2")] = (value as i64 & 0xffffff) as u32
            }
            (Self::Gradient(g), "no_color" | "no_color2") => {
                g.disabled[usize::from(param == "no_color2")] = value != 0.0
            }
            (Self::Gradient(g), "type") if value == 0.0 || value == 1.0 => g.radial = value == 1.0,
            (Self::Gradient(g), "blend")
                if value.fract() == 0.0 && (0.0..=12.0).contains(&value) =>
            {
                g.blend = value as u8
            }
            (Self::Blur { radius, .. }, "size") => *radius = value.clamp(0.0, 1000.0) as u32,
            (Self::Border { radius, .. }, "size") => {
                *radius = value.round_ties_even().clamp(0.0, 500.0) as u32
            }
            (Self::Border { blur, .. }, "blur") => {
                *blur = value.round_ties_even().clamp(0.0, 100.0) as u32
            }
            (Self::Border { color, .. }, "color") => *color = (value as i64 & 0xffffff) as u32,
            (Self::BorderBlur { radius, .. }, "size") => {
                *radius = value.round_ties_even().clamp(0.0, 2000.0) as u32
            }
            (
                Self::BorderBlur { alpha, .. },
                "透明度边缘模糊" | "边缘模糊透明度" | "透明度の境界をぼかす" | "blur_alpha",
            ) => *alpha = value.round_ties_even() != 0.0,
            (Self::BorderBlur { aspect, .. }, "长宽比" | "横纵比" | "縦横比" | "aspect") => {
                *aspect = (value.clamp(-100.0, 100.0) * 10.0) as i32
            }
            (Self::Blur { aspect, .. }, "长宽比" | "横纵比" | "縦横比" | "aspect") => {
                *aspect = (value.clamp(-100.0, 100.0) * 10.0).round() as i32
            }
            (Self::Blur { glow, .. }, "发光强度" | "発光強度" | "glow") => {
                *glow = value.clamp(0.0, 60.0) as u32
            }
            (
                Self::Blur { fixed, .. } | Self::DirectionalBlur { fixed, .. },
                "固定大小" | "サイズ固定" | "fixed",
            ) => *fixed = value != 0.0,
            (Self::Monochrome { color, .. }, "color") => *color = (value as i64 & 0xffffff) as u32,
            (Self::Monochrome { strength, .. }, "strength") => {
                *strength = (value.clamp(0.0, 100.0) / 100.0) as f32
            }
            (Self::Monochrome { preserve_luma, .. }, "preserveLuma") => {
                *preserve_luma = value != 0.0
            }
            (Self::Clip { left, .. }, "left") => *left = value as u32,
            (Self::Clip { top, .. }, "top") => *top = value as u32,
            (Self::Clip { right, .. }, "right") => *right = value as u32,
            (Self::Clip { bottom, .. }, "bottom") => *bottom = value as u32,
            (Self::Mosaic { size, .. }, "size") => *size = lua_integer(value).clamp(1, 2000) as u32,
            (Self::Mosaic { tile, .. }, "瓷砖风格" | "タイル風" | "tile") => {
                *tile = value.round_ties_even() != 0.0
            }
            (Self::Invert { flip_x, .. }, "flipX") => *flip_x = value != 0.0,
            (Self::Invert { flip_y, .. }, "flipY") => *flip_y = value != 0.0,
            (Self::Invert { luma, .. }, "luma") => *luma = value != 0.0,
            (Self::Invert { chroma, .. }, "chroma") => *chroma = value != 0.0,
            (Self::Invert { alpha, .. }, "alpha") => *alpha = value != 0.0,
            (Self::DiagonalClip { center, .. }, "centerX" | "centerY") => {
                center[usize::from(param == "centerY")] =
                    lua_integer(value).clamp(-2000, 2000) as f32
            }
            (Self::DiagonalClip { angle, .. }, "angle") => {
                // Scaled tracks use a truncating 64-bit FISTP and retain its
                // low 32 bits (zero for the indefinite result), not lua_tointeger.
                let scaled = value * 10.0;
                let tenths = if (i64::MIN as f64..-(i64::MIN as f64)).contains(&scaled) {
                    scaled as i64 as i32
                } else {
                    0
                };
                *angle = tenths.clamp(-36000, 36000) as f32 / 10.0;
            }
            (Self::DiagonalClip { width, .. }, "width") => {
                *width = lua_integer(value).clamp(-2000, 2000) as f32
            }
            (Self::DiagonalClip { blur, .. }, "blur") => {
                *blur = lua_integer(value).clamp(0, 2000) as f32
            }
            _ => return false,
        }
        true
    }

    /// Aspect is in tenths of a percent, as on the classic trackbar.
    pub fn blur_radii(radius: u32, aspect: i32) -> (u32, u32) {
        Self::aspect_radii(radius.min(1000), aspect)
    }

    pub fn border_radii(radius: u32, aspect: i32, w: u32, h: u32) -> (u32, u32) {
        let (rx, ry) = Self::aspect_radii(radius.min(2000), aspect);
        (rx.min(w / 2), ry.min(h / 2))
    }

    fn aspect_radii(radius: u32, aspect: i32) -> (u32, u32) {
        let aspect = aspect.clamp(-1000, 1000);
        (
            radius * (1000 + aspect.min(0)) as u32 / 1000,
            radius * (1000 - aspect.max(0)) as u32 / 1000,
        )
    }

    /// Unit normal towards the retained half-plane in image coordinates:
    /// zero degrees cuts the bottom, 90 cuts the left. Snap cardinal axes so
    /// a hard cut through a pixel centre doesn't change sides along a row.
    pub fn clip_normal(angle: f32) -> [f32; 2] {
        let (s, c) = angle.to_radians().sin_cos();
        [s, -c].map(|v| if v.abs() < 1e-6 { 0.0 } else { v })
    }

    /// Reserve space for the leading margin first, then the trailing margin.
    pub fn expansion(size: u32, before: u32, after: u32) -> (u32, u32) {
        let space = (super::MAX_SCRIPT_DIMENSION as u32).saturating_sub(size);
        let before = before.min(space);
        (before, after.min(space - before))
    }

    /// Classic checks whether the unadjusted axis can double before cropping.
    /// A mirror with no room is skipped, even with a negative boundary.
    pub fn mirror_fits(direction: u8, width: u32, height: u32) -> bool {
        let size = if direction < 2 { height } else { width };
        size <= super::MAX_SCRIPT_DIMENSION as u32 / 2
    }

    /// Displacement of the old image centre in the new canvas, in pixels.
    pub(super) fn center_shift(self, (width, height): (u32, u32), (w, h): (u32, u32)) -> [f64; 2] {
        if w == 0 || h == 0 {
            return [0.0; 2];
        }
        let diff = |a: u32, b: u32| (f64::from(a) - f64::from(b)) * 0.5;
        match self {
            Self::RadialBlur(r) => r.margins(width, height).map(|(a, b)| diff(a, b)),
            Self::Mirror {
                direction,
                move_center: false,
                ..
            } => {
                let sign = if direction.is_multiple_of(2) {
                    1.0
                } else {
                    -1.0
                };
                [sign * diff(w, width), sign * diff(h, height)]
            }
            Self::Expand {
                left,
                top,
                right,
                bottom,
                ..
            } => {
                let (l, r) = Self::expansion(width, left, right);
                let (t, b) = Self::expansion(height, top, bottom);
                [diff(l, r), diff(t, b)]
            }
            Self::Clip {
                left,
                top,
                right,
                bottom,
            } => [diff(right, left), diff(bottom, top)],
            _ => [0.0; 2],
        }
    }

    /// A sub-pixel radial band makes the original filter skip the buffer
    /// swap and preserve the pivot, even with a nonzero inner radius.
    pub fn polar_band(width: u32, height: u32) -> u32 {
        if width == 0 || height == 0 {
            return 0;
        }
        ((f64::from(width) + f64::from(height)) / std::f64::consts::PI) as u32
    }

    /// Known image sizes must change before Lua reads obj.w/obj.h again.
    pub fn dimensions(self, width: u32, height: u32) -> (u32, u32) {
        match self {
            Self::Glow(_) => (width, height),
            Self::QuarterTurns(1 | 3) => (height, width),
            Self::Mask(m) if !m.invert && m.figure_size().contains(&0) => (0, 0),
            Self::Border { radius, .. } => {
                if width == 0 || height == 0 {
                    return (width, height);
                }
                let radius = radius.min(500);
                // When the kernel exceeds either axis, classic temporarily
                // pads both before fitting the outline, then trims that pad.
                let small = width.min(height) <= 2 * radius;
                let room = |size| {
                    let pad = if small {
                        (2 * radius).saturating_sub(size) / 2 + 1
                    } else {
                        0
                    };
                    ((super::MAX_SCRIPT_DIMENSION as u32).saturating_sub(size) / 2)
                        .saturating_sub(pad)
                };
                let growth = 2 * radius.min(room(width)).min(room(height));
                (width + growth, height + growth)
            }
            Self::Raster {
                width: amplitude,
                height: wavelength,
                vertical,
                ..
            } => {
                if width == 0 || height == 0 || wavelength == 0 {
                    return (width, height);
                }
                let size = if vertical { height } else { width };
                let room = (super::MAX_SCRIPT_DIMENSION as u32).saturating_sub(size) / 2;
                let expanded = size + 2 * amplitude.min(2000).min(room);
                if vertical {
                    (width, expanded)
                } else {
                    (expanded, height)
                }
            }
            Self::Polar { inner, scale, .. } => {
                // Truncate before scaling as well as after.
                let base = Self::polar_band(width, height);
                if base == 0 {
                    return (width, height);
                }
                let band = u64::from(base) * u64::from(scale.clamp(1000, 8000)) / 1000;
                let radius =
                    (band + u64::from(inner.min(2000))).min(super::MAX_SCRIPT_DIMENSION as u64 / 2);
                let side = radius as u32 * 2;
                (side, side)
            }
            Self::ImageLoop { count, .. } => {
                if width == 0 || height == 0 {
                    return (0, 0);
                }
                // Fit a whole number of copies. The limiting axis determines
                // the size of one tile; round the other down, never to zero.
                let [nx, ny] = count.map(|n| n.clamp(1, 400));
                let max = super::MAX_SCRIPT_DIMENSION as u32;
                let mut w = width.min(max / nx);
                let mut h = height.min(max / ny);
                let by_width = u64::from(w) * u64::from(height);
                let by_height = u64::from(h) * u64::from(width);
                if by_width > by_height {
                    w = (by_height / u64::from(height)).max(1) as u32;
                } else {
                    h = (by_width / u64::from(width)).max(1) as u32;
                }
                (w * nx, h * ny)
            }
            Self::Mirror {
                direction,
                boundary,
                ..
            } => {
                if !Self::mirror_fits(direction, width, height) {
                    return (width, height);
                }
                let size = if direction < 2 { height } else { width };
                let limit = super::MAX_SCRIPT_DIMENSION as u32 / 2;
                let half = size.saturating_add_signed(boundary).min(limit);
                if half == 0 {
                    (0, 0)
                } else if direction < 2 {
                    (width, half * 2)
                } else {
                    (half * 2, height)
                }
            }
            Self::Expand {
                left,
                top,
                right,
                bottom,
                ..
            } => {
                let (l, r) = Self::expansion(width, left, right);
                let (t, b) = Self::expansion(height, top, bottom);
                (width + l + r, height + t + b)
            }
            Self::Resize {
                tracks: [scale, x, y],
                pixels,
                ..
            } => {
                if pixels {
                    return (x / 100, y / 100);
                }
                // ExEdit rounds each axis twice: once after the common scale
                // and again after the axis-specific percentage.
                let scaled = |size: u32, rate: u32| {
                    ((u64::from(size) * u64::from(rate) + 5000) / 10_000).min(u64::from(u32::MAX))
                        as u32
                };
                (
                    scaled(scaled(width, scale), x),
                    scaled(scaled(height, scale), y),
                )
            }
            Self::RgbSplit(split) => {
                let [x, y] = split.displacement().map(i32::unsigned_abs);
                (width.saturating_add(2 * x), height.saturating_add(2 * y))
            }
            Self::RadialBlur(r) => {
                let [(l, right), (t, bottom)] = r.margins(width, height);
                (width + l + right, height + t + bottom)
            }
            Self::DirectionalBlur {
                radius,
                fixed: false,
                ..
            } => {
                let pad = 2 * radius.min(500);
                (width.saturating_add(pad), height.saturating_add(pad))
            }
            Self::Blur {
                radius,
                aspect,
                fixed: false,
                ..
            } => {
                let (x, y) = Self::blur_radii(radius, aspect);
                (width.saturating_add(2 * x), height.saturating_add(2 * y))
            }
            Self::Clip {
                left,
                top,
                right,
                bottom,
            } => (
                width.saturating_sub(left).saturating_sub(right),
                height.saturating_sub(top).saturating_sub(bottom),
            ),
            _ => (width, height),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty mapping leaves every key resolving to itself, which is the path a
    /// script takes when it spells a track in its own language.
    const DIRECT: FilterMapping = FilterMapping {
        effect_id: "test",
        aliases: &[],
        tracks: &[],
        colors: &[],
        integers: &[],
        flags: &[],
    };

    fn filter(id: &str) -> ScriptFilter {
        ScriptFilter::new(id, 0.0, [320, 180]).expect("known filter id")
    }

    #[test]
    fn unknown_keys_are_refused_without_touching_the_filter() {
        let mut filter = filter("aviutl_mask");
        let before = filter;
        assert!(!filter.set(&DIRECT, "not-a-track", 1.0, 0));
        assert_eq!(filter, before);
    }

    #[test]
    fn quarter_turns_wrap_instead_of_growing() {
        let mut filter = filter("aviutl_rotation");
        for (value, expected) in [(1.0, 1), (-1.0, 3), (9.0, 0), (2.7, 2), (-3.0, 1)] {
            assert!(filter.set(&DIRECT, "turns", value, 0), "value {value}");
            assert_eq!(
                filter,
                ScriptFilter::QuarterTurns(expected),
                "value {value}"
            );
        }
    }

    #[test]
    fn mask_type_only_accepts_the_eight_figure_indices() {
        let mut filter = filter("aviutl_mask");
        assert!(filter.set(&DIRECT, "type", 7.0, 0));
        // A fraction is not a figure, and 8 is past the last one.
        assert!(!filter.set(&DIRECT, "type", 3.5, 0));
        assert!(!filter.set(&DIRECT, "type", 8.0, 0));
        assert_eq!(
            filter,
            ScriptFilter::Mask(ScriptMask {
                kind: 7,
                ..Default::default()
            })
        );
    }

    #[test]
    fn mask_size_rounds_half_to_even_and_clamps_to_the_track_range() {
        let mut filter = filter("aviutl_mask");
        for (value, expected) in [(12.5, 12), (13.5, 14), (-4.0, 0), (9_000.0, 4_000)] {
            assert!(filter.set(&DIRECT, "大小", value, 0), "value {value}");
            assert_eq!(
                filter,
                ScriptFilter::Mask(ScriptMask {
                    size: expected,
                    ..Default::default()
                }),
                "value {value}"
            );
        }
    }

    #[test]
    fn mask_tracks_scale_to_tenths_and_hundredths_of_the_display_unit() {
        let mut filter = filter("aviutl_mask");
        assert!(filter.set(&DIRECT, "长宽比", 50.0, 0));
        assert!(filter.set(&DIRECT, "旋转", 90.0, 0));
        assert!(filter.set(&DIRECT, "X", -4000.0, 0));
        assert_eq!(
            filter,
            ScriptFilter::Mask(ScriptMask {
                aspect: 500,
                angle: 9_000,
                center: [-40_000, 0],
                ..Default::default()
            })
        );
    }

    #[test]
    fn non_finite_values_are_refused_where_classic_has_no_conversion() {
        let mut filter = filter("blur");
        let before = filter;
        assert!(!filter.set(&DIRECT, "size", f64::NAN, 0));
        assert!(!filter.set(&DIRECT, "size", f64::INFINITY, 0));
        assert_eq!(filter, before);
    }

    #[test]
    fn mosaic_size_converts_a_non_finite_value_the_way_classic_does() {
        let mut filter = filter("mosaic");
        // Classic converts through a saturating integer, so NaN becomes the
        // integer minimum and then clamps to the first valid size.
        assert!(filter.set(&DIRECT, "size", f64::NAN, 0));
        assert_eq!(
            filter,
            ScriptFilter::Mosaic {
                size: 1,
                tile: false
            }
        );
        assert!(filter.set(&DIRECT, "size", 0.0, 0));
        assert_eq!(
            filter,
            ScriptFilter::Mosaic {
                size: 1,
                tile: false
            }
        );
        assert!(filter.set(&DIRECT, "size", 9_000.0, 0));
        assert_eq!(
            filter,
            ScriptFilter::Mosaic {
                size: 2_000,
                tile: false
            }
        );
    }

    #[test]
    fn edge_detection_parameters_convert_to_twelve_bit_units() {
        let mut filter = filter("edge_detection");
        assert!(filter.set(&DIRECT, "strength", 1_000.0, 0));
        assert!(filter.set(&DIRECT, "threshold", 100.0, 0));
        assert!(filter.set(&DIRECT, "color", 0x0123_4567_u32 as f64, 0));
        assert_eq!(
            filter,
            ScriptFilter::EdgeDetection {
                gain: 40_960,
                threshold: 4_096,
                luma: true,
                alpha: false,
                color: 0x23_4567,
            }
        );
    }

    #[test]
    fn raster_and_image_loop_tracks_clamp_to_their_editable_ranges() {
        let mut raster = filter("raster");
        assert!(raster.set(&DIRECT, "width", 5_000.0, 0));
        assert!(raster.set(&DIRECT, "speed", -100.0, 0));
        assert_eq!(
            raster,
            ScriptFilter::Raster {
                width: 2_000,
                height: 100,
                speed: -4_000,
                time: 0.0,
                vertical: false,
                random: false,
            }
        );

        let mut looped = filter("image_loop");
        assert!(looped.set(&DIRECT, "countX", 0.0, 0));
        assert!(looped.set(&DIRECT, "countY", 401.0, 0));
        assert_eq!(
            looped,
            ScriptFilter::ImageLoop {
                count: [1, 400],
                offset: [0, 0],
            }
        );
    }
}
