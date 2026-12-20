//! Pure image-editing core for Proxima-Screen-editing.
//!
//! This crate contains no OS/process/IPC code so that it can be exhaustively
//! tested and audited under Miri. Every public operation is bounds-checked and
//! every allocation derived from untrusted input is guarded by [`Limits`].
#![forbid(unsafe_code)]

mod codec;
mod geometry;
mod history;
mod limits;
mod monet;
mod render;
mod stroke;

pub use codec::{decode_png, encode_png};
pub use geometry::{compute_display, normalize_crop, DisplayLayout, RectI};
pub use history::Document;
pub use limits::{
    Limits, HARD_MAX_IMAGE_PIXELS, HARD_MAX_IMAGE_SIDE, HARD_MAX_PNG_BYTES,
    HARD_MAX_POINTS_PER_STROKE, HARD_MAX_STROKES, HARD_MAX_STROKE_WIDTH, HARD_MAX_TOTAL_POINTS,
};
pub use monet::{
    contrast_ratio, extract_theme, extract_theme_default, hex_rgb, oklch_to_rgb8,
    relative_luminance, rgb8_to_oklch, Lch, MonetOptions, ThemePalette, ThemeRepresentative,
    ThemeToken, ALGORITHM_VERSION, SCHEMA_VERSION, TOKEN_KEYS,
};
pub use render::render_cropped;
pub use stroke::{RgbColor, Stroke, StrokePoint, MAX_STROKE_COORD};

/// Pixels are stored as non-premultiplied RGBA8, row-major, 4 bytes per pixel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl RgbaImage {
    /// Constructs an image after verifying dimensions and buffer length.
    pub fn from_rgba(width: u32, height: u32, data: Vec<u8>) -> Result<Self, CoreError> {
        let expected = (width as u64)
            .checked_mul(height as u64)
            .and_then(|p| p.checked_mul(4))
            .ok_or_else(|| CoreError::InvalidImage("图像尺寸溢出".to_owned()))?;
        if width == 0 || height == 0 {
            return Err(CoreError::InvalidImage("图像尺寸不能为 0".to_owned()));
        }
        if data.len() as u64 != expected {
            return Err(CoreError::InvalidImage(format!(
                "图像缓冲区长度不匹配：期望 {expected} 字节，实际 {}",
                data.len()
            )));
        }
        Ok(Self {
            width,
            height,
            data,
        })
    }

    pub fn new_blank(width: u32, height: u32) -> Result<Self, CoreError> {
        let len = (width as u64)
            .checked_mul(height as u64)
            .and_then(|p| p.checked_mul(4))
            .ok_or_else(|| CoreError::InvalidImage("图像尺寸溢出".to_owned()))?;
        let len =
            usize::try_from(len).map_err(|_| CoreError::InvalidImage("图像过大".to_owned()))?;
        if width == 0 || height == 0 {
            return Err(CoreError::InvalidImage("图像尺寸不能为 0".to_owned()));
        }
        Ok(Self {
            width,
            height,
            data: vec![0; len],
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn into_data(self) -> Vec<u8> {
        self.data
    }

    /// Returns a copy of one pixel as `[r, g, b, a]`.
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let i = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let p = self.data.get(i..i + 4)?;
        Some([p[0], p[1], p[2], p[3]])
    }
}

/// Errors returned by the editing core. Messages are user-presentable Chinese;
/// `code()` values are stable machine-readable identifiers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    #[error("{0}")]
    InvalidImage(String),
    #[error("{0}")]
    LimitsExceeded(String),
    #[error("{0}")]
    InvalidPng(String),
    #[error("{0}")]
    Encode(String),
    #[error("{0}")]
    InvalidStroke(String),
    #[error("{0}")]
    InvalidCrop(String),
}

impl CoreError {
    pub fn code(&self) -> &'static str {
        match self {
            CoreError::InvalidImage(_) => "invalid_image",
            CoreError::LimitsExceeded(_) => "limits_exceeded",
            CoreError::InvalidPng(_) => "invalid_png",
            CoreError::Encode(_) => "encode_failed",
            CoreError::InvalidStroke(_) => "invalid_stroke",
            CoreError::InvalidCrop(_) => "invalid_crop",
        }
    }
}
