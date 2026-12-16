//! Named filters applied to the current script image. Lua uses display units,
//! not the fixed-point integers found in serialized trackbars.

use super::mapping::{FilterMapping, filter_mapping};

// Script-only operations have no editable catalogue entry. Do not advertise
// them to the object-file importer as native filters.
const INVERT: FilterMapping = FilterMapping {
    effect_id: "aviutl_invert",
    aliases: &["反转", "反転", "Invert"],
    tracks: &[],
    colors: &[],
    integers: &[],
    flags: &[
        (&["左右翻转", "左右反転"], "flipX"),
        (&["上下翻转", "上下反転"], "flipY"),
        (&["亮度反转", "輝度反転"], "luma"),
        (&["色相反转", "色相反転"], "chroma"),
        (&["透明度反转", "透明度反転"], "alpha"),
    ],
};

pub(super) fn script_filter_mapping(name: &str) -> Option<&'static FilterMapping> {
    if INVERT.aliases.contains(&name) {
        Some(&INVERT)
    } else {
        filter_mapping(name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScriptFilter {
    Blur {
        radius: u32,
        aspect: i32,
        fixed: bool,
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
    pub(super) fn new(id: &str) -> Option<Self> {
        Some(match id {
            "blur" => Self::Blur {
                radius: 5,
                aspect: 0,
                fixed: false,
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
            "mosaic" => Self::Mosaic { size: 10 },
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
                blur: 0.0,
            },
            _ => return None,
        })
    }

    pub(super) fn set(&mut self, mapping: &FilterMapping, key: &str, value: f64) -> bool {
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
        match (self, param) {
            (Self::Blur { radius, .. }, "size") => *radius = value.clamp(0.0, 500.0) as u32,
            (Self::Blur { aspect, .. }, "长宽比" | "横纵比" | "縦横比" | "aspect") => {
                *aspect = value.clamp(-100.0, 100.0) as i32
            }
            (Self::Blur { fixed, .. }, "固定大小" | "サイズ固定" | "fixed") => {
                *fixed = value != 0.0
            }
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
            (Self::Mosaic { size }, "size") => *size = (value as u32).max(1),
            (Self::Invert { flip_x, .. }, "flipX") => *flip_x = value != 0.0,
            (Self::Invert { flip_y, .. }, "flipY") => *flip_y = value != 0.0,
            (Self::Invert { luma, .. }, "luma") => *luma = value != 0.0,
            (Self::Invert { chroma, .. }, "chroma") => *chroma = value != 0.0,
            (Self::Invert { alpha, .. }, "alpha") => *alpha = value != 0.0,
            (Self::DiagonalClip { center, .. }, "centerX") => center[0] = value as f32,
            (Self::DiagonalClip { center, .. }, "centerY") => center[1] = value as f32,
            (Self::DiagonalClip { angle, .. }, "angle") => *angle = (value % 360.0) as f32,
            (Self::DiagonalClip { width, .. }, "width") => *width = value as f32,
            (Self::DiagonalClip { blur, .. }, "blur") => *blur = value.max(0.0) as f32,
            _ => return false,
        }
        true
    }

    pub fn blur_radii(radius: u32, aspect: i32) -> (u32, u32) {
        let aspect = aspect.clamp(-100, 100);
        let radius = radius.min(500);
        (
            radius * (100 + aspect.min(0)) as u32 / 100,
            radius * (100 - aspect.max(0)) as u32 / 100,
        )
    }

    /// Unit normal towards the retained half-plane in image coordinates:
    /// zero degrees cuts the bottom, 90 cuts the left. Snap cardinal axes so
    /// a hard cut through a pixel centre doesn't change sides along a row.
    pub fn clip_normal(angle: f32) -> [f32; 2] {
        let (s, c) = angle.to_radians().sin_cos();
        [s, -c].map(|v| if v.abs() < 1e-6 { 0.0 } else { v })
    }

    /// Known image sizes must change before Lua reads obj.w/obj.h again.
    pub fn dimensions(self, width: u32, height: u32) -> (u32, u32) {
        match self {
            Self::Blur {
                radius,
                aspect,
                fixed: false,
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
