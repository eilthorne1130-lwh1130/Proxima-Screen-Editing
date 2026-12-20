//! Native Monet-style dynamic color extraction.
//!
//! This module is a self-contained Rust port of the OKLCH "Monet" palette
//! engine: it extracts representative colors from an [`RgbaImage`], applies a
//! gentle perceptual style treatment, and derives a complete dark UI theme
//! whose text, accent and status tokens are contrast-checked against the
//! quantized surfaces they are drawn on.
//!
//! Everything here is native to this crate: it performs no I/O, reads no
//! configuration, and has no dependency on (or connection to) any external
//! color service. All style decisions happen in OKLCH; sRGB is only I/O.
//!
//! # Deviations from the reference Python engine
//!
//! - Images arrive already decoded as straight RGBA8, so PNG/ICC/EXIF
//!   handling is out of scope.
//! - When the image is larger than `sample_size`, the reference resizes each
//!   premultiplied channel with Pillow's LANCZOS filter. This module
//!   approximates that with a deterministic, separable premultiplied-alpha
//!   area (box) filter that keeps the same truncating premultiply, 8-bit
//!   intermediate quantization, alpha cutoff and un-premultiply rules. Images
//!   whose largest side is at most `sample_size` take the exact same path as
//!   the reference (no resampling at all).
//! - All rounding uses Python's round-half-to-even semantics
//!   ([`f64::round_ties_even`]).
//! - If downsampling averages a tiny opaque detail below the alpha cutoff even
//!   though the source image has pixels with `alpha >= 8`, candidate
//!   extraction falls back to the source pixels so that [`extract_theme`]
//!   returns `None` only when the source really has nothing to extract.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::OnceLock;

use crate::RgbaImage;

/// Version of the extraction/styling/theme algorithm (mirrors the reference
/// engine's `ALGORITHM_VERSION`).
pub const ALGORITHM_VERSION: u32 = 1;

/// Version of the palette contract (mirrors `SCHEMA_VERSION`).
pub const SCHEMA_VERSION: u32 = 1;

/// Every token key produced by [`extract_theme`], in presentation order.
pub const TOKEN_KEYS: [&str; 23] = [
    "background",
    "surface",
    "surfaceVariant",
    "surfaceElevated",
    "surfaceHover",
    "surfaceActive",
    "primary",
    "onPrimary",
    "secondary",
    "tertiary",
    "accent",
    "onAccent",
    "text",
    "textSecondary",
    "textMuted",
    "border",
    "borderStrong",
    "focus",
    "success",
    "warning",
    "error",
    "info",
    "scrim",
];

const EPS: f64 = 1e-8;

// --- Extraction constants -------------------------------------------------

/// Alpha below ~3% does not meaningfully contribute.
const ALPHA_CUTOFF: u8 = 8;
/// OKLab distance under which two cluster medoids are merged.
const MERGE_DISTANCE: f64 = 0.045;
/// Maximum number of 6-bit sRGB candidates fed to k-means.
const MAX_CANDIDATES: usize = 768;
/// Number of bins in the 6-bit-per-channel sRGB grid (64^3).
const BIN_COUNT: usize = 64 * 64 * 64;
/// k-means iteration cap.
const KMEANS_ITERATIONS: usize = 20;

// --- Stylize constants ----------------------------------------------------

const NEIGHBOR_WINDOW: f64 = 40.0;
const MAX_HUE_PULL: f64 = 10.0;
const CHROMA_CAP: f64 = 0.22;
const NEUTRAL_CHROMA: f64 = 0.016;
const CHROMATIC_THRESHOLD: f64 = 0.025;

// --- Theme constants ------------------------------------------------------

const TEXT_RATIO: f64 = 7.0;
const SECONDARY_TEXT_RATIO: f64 = 4.5;
const ACCENT_RATIO: f64 = 4.5;
const BORDER_RATIO: f64 = 3.0;
const STATUS_RATIO: f64 = 4.5;

/// (token name, anchor hue, anchor chroma), in the reference engine's order.
const STATUS_ANCHORS: [(&str, f64, f64); 4] = [
    ("error", 27.0, 0.125),
    ("warning", 78.0, 0.105),
    ("success", 148.0, 0.095),
    ("info", 255.0, 0.075),
];

// --- Public API types -----------------------------------------------------

/// Options controlling [`extract_theme`].
#[derive(Debug, Clone, PartialEq)]
pub struct MonetOptions {
    /// How far to travel from the sampled colors toward the Monet style
    /// target. Clamped to `0.0..=1.0`; default `0.6`.
    pub strength: f32,
    /// Number of representative clusters/colors, clamped to `1..=12`;
    /// default `8`.
    pub representatives: usize,
    /// Maximum side of the downsampled analysis image, clamped to
    /// `64..=1024`; default `384`.
    pub sample_size: u32,
}

impl Default for MonetOptions {
    fn default() -> Self {
        Self {
            strength: 0.6,
            representatives: 8,
            sample_size: 384,
        }
    }
}

/// One resolved theme color.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ThemeToken {
    /// 8-bit sRGB channels.
    pub rgb: [u8; 3],
    /// Opacity in `0.0..=1.0`, rounded to 4 decimal places.
    pub alpha: f32,
    /// Lowercase `#rrggbb` string matching `rgb` (alpha is not encoded).
    pub hex: String,
}

/// One stylized scene representative, kept for UI previews and inspection.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ThemeRepresentative {
    /// Stylized 8-bit sRGB color.
    pub rgb: [u8; 3],
    /// Lowercase `#rrggbb` for `rgb`.
    pub hex: String,
    /// Sampled source color before styling.
    pub source_rgb: [u8; 3],
    /// Lowercase `#rrggbb` for `source_rgb`.
    pub source_hex: String,
    /// Fraction of the retained representative weight, rounded to 6 decimals.
    pub share: f32,
    /// Stylized OKLCH lightness, rounded to 4 decimals.
    pub lightness: f32,
    /// Stylized OKLCH chroma, rounded to 4 decimals.
    pub chroma: f32,
    /// Stylized OKLCH hue in degrees, rounded to 2 decimals.
    pub hue: f32,
}

/// Complete Monet-style dark theme derived from an image.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ThemePalette {
    /// Exactly the 23 keys in [`TOKEN_KEYS`].
    pub tokens: BTreeMap<String, ThemeToken>,
    /// Ambient hue of the scene in degrees, rounded to 3 decimals.
    pub ambient_hue: f32,
    /// Ambient hue coherence in `0.0..=1.0`, rounded to 4 decimals.
    pub ambient_strength: f32,
    /// Minimum contrast of `primary` against the six surfaces.
    pub primary_contrast: f32,
    /// Minimum contrast of `accent` against the six surfaces.
    pub accent_contrast: f32,
    /// Minimum contrast of `text` against the five text backgrounds.
    pub text_contrast: f32,
    /// Minimum contrast of `textSecondary`/`textMuted` against the text
    /// backgrounds.
    pub secondary_text_contrast: f32,
    /// Minimum contrast of `border` against `surfaceVariant` and
    /// `surfaceElevated`.
    pub border_contrast: f32,
    /// Stylized scene colors, ordered by descending share then RGB.
    pub representatives: Vec<ThemeRepresentative>,
    /// Number of visible (`alpha >= 8`) pixels analyzed after downsampling.
    pub sampled_pixels: usize,
    /// Fraction of total alpha weight retained in the top candidates
    /// (`1.0` when not truncated).
    pub coverage: f32,
}

impl ThemePalette {
    /// Looks up a token by its canonical key.
    pub fn token(&self, key: &str) -> Option<&ThemeToken> {
        self.tokens.get(key)
    }
}

// --- Perceptual color math -------------------------------------------------

/// A color in OKLCH: perceptual lightness `0..=1`, chroma `>= 0`, hue in
/// degrees `0..360`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lch {
    pub lightness: f64,
    pub chroma: f64,
    pub hue: f64,
}

#[inline]
fn clamp(value: f64, low: f64, high: f64) -> f64 {
    if value < low {
        low
    } else if value > high {
        high
    } else {
        value
    }
}

/// Python's `round()` for floats: round half to even.
#[inline]
fn py_round(value: f64) -> f64 {
    value.round_ties_even()
}

/// Maps an angle in degrees into `[0, 360)`, normalizing `-0.0` to `0.0`.
#[inline]
fn normalize_hue(hue: f64) -> f64 {
    let normalized = hue.rem_euclid(360.0);
    if normalized == 0.0 || normalized >= 360.0 {
        0.0
    } else {
        normalized
    }
}

#[inline]
fn srgb_to_linear(channel: f64) -> f64 {
    if channel <= 0.04045 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn linear_to_srgb(channel: f64) -> f64 {
    if channel <= 0.0031308 {
        12.92 * channel
    } else {
        1.055 * channel.powf(1.0 / 2.4) - 0.055
    }
}

/// Lazily-built lookup table for sRGB 8-bit channel -> linear light.
fn linear_lut() -> &'static [f64; 256] {
    static LUT: OnceLock<[f64; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut lut = [0.0f64; 256];
        let mut i = 0;
        while i < 256 {
            lut[i] = srgb_to_linear(i as f64 / 255.0);
            i += 1;
        }
        lut
    })
}

fn rgb8_to_oklab(rgb: [u8; 3]) -> [f64; 3] {
    let lut = linear_lut();
    let r = lut[rgb[0] as usize];
    let g = lut[rgb[1] as usize];
    let b = lut[rgb[2] as usize];

    let l_ = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m_ = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s_ = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();

    let lightness = 0.2104542553 * l_ + 0.7936177850 * m_ - 0.0040720468 * s_;
    let a = 1.9779984951 * l_ - 2.4285922050 * m_ + 0.4505937099 * s_;
    let b_ = 0.0259040371 * l_ + 0.7827717662 * m_ - 0.8086757660 * s_;
    [lightness, a, b_]
}

fn lch_to_linear_srgb(lightness: f64, chroma: f64, hue: f64) -> [f64; 3] {
    let angle = hue.to_radians();
    let a = chroma * angle.cos();
    let b = chroma * angle.sin();

    let l_ = lightness + 0.3963377774 * a + 0.2158037573 * b;
    let m_ = lightness - 0.1055613458 * a - 0.0638541728 * b;
    let s_ = lightness - 0.0894841775 * a - 1.2914855480 * b;

    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;

    [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    ]
}

#[inline]
fn in_gamut(rgb: [f64; 3]) -> bool {
    rgb.iter()
        .all(|&channel| (-1e-7..=1.0 + 1e-7).contains(&channel))
}

#[inline]
fn linear_channel_to_u8(linear: f64) -> u8 {
    let srgb = linear_to_srgb(clamp(linear, 0.0, 1.0));
    let rounded = py_round(clamp(srgb, 0.0, 1.0) * 255.0);
    clamp(rounded, 0.0, 255.0) as u8
}

/// Converts OKLCH to 8-bit sRGB, reducing chroma with a binary search only
/// when the requested color falls outside the sRGB gamut.
pub fn oklch_to_rgb8(lightness: f64, chroma: f64, hue: f64) -> [u8; 3] {
    let lightness = clamp(lightness, 0.0, 1.0);
    let chroma = chroma.max(0.0);
    let mut rgb = lch_to_linear_srgb(lightness, chroma, hue);

    if !in_gamut(rgb) {
        let mut low = 0.0;
        let mut high = chroma;
        for _ in 0..28 {
            let mid = (low + high) * 0.5;
            if in_gamut(lch_to_linear_srgb(lightness, mid, hue)) {
                low = mid;
            } else {
                high = mid;
            }
        }
        rgb = lch_to_linear_srgb(lightness, low, hue);
    }

    [
        linear_channel_to_u8(rgb[0]),
        linear_channel_to_u8(rgb[1]),
        linear_channel_to_u8(rgb[2]),
    ]
}

/// Converts 8-bit sRGB to OKLCH.
pub fn rgb8_to_oklch(rgb: [u8; 3]) -> Lch {
    let [lightness, a, b] = rgb8_to_oklab(rgb);
    let chroma = a.hypot(b);
    let hue = if chroma > EPS {
        normalize_hue(b.atan2(a).to_degrees())
    } else {
        0.0
    };
    Lch {
        lightness,
        chroma,
        hue,
    }
}

fn lab_distance(a: [f64; 3], b: [f64; 3]) -> f64 {
    let d0 = a[0] - b[0];
    let d1 = a[1] - b[1];
    let d2 = a[2] - b[2];
    ((d0 * d0) + (d1 * d1) + (d2 * d2)).sqrt()
}

/// WCAG relative luminance of an 8-bit sRGB color.
pub fn relative_luminance(rgb: [u8; 3]) -> f64 {
    let lut = linear_lut();
    0.2126 * lut[rgb[0] as usize] + 0.7152 * lut[rgb[1] as usize] + 0.0722 * lut[rgb[2] as usize]
}

/// WCAG contrast ratio between two opaque 8-bit sRGB colors.
pub fn contrast_ratio(foreground: [u8; 3], background: [u8; 3]) -> f64 {
    let first = relative_luminance(foreground);
    let second = relative_luminance(background);
    let (lighter, darker) = if first >= second {
        (first, second)
    } else {
        (second, first)
    };
    (lighter + 0.05) / (darker + 0.05)
}

/// Signed shortest rotation from one hue to another, in `[-180, 180)`.
fn hue_delta(from_hue: f64, to_hue: f64) -> f64 {
    (to_hue - from_hue + 180.0).rem_euclid(360.0) - 180.0
}

/// Weighted circular mean. Returns `(hue_degrees, resultant_length)`.
fn circular_hue_mean(samples: &[(f64, f64)]) -> (f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut x = 0.0f64;
    for &(hue, weight) in samples {
        x += weight * hue.to_radians().cos();
    }
    let mut y = 0.0f64;
    for &(hue, weight) in samples {
        y += weight * hue.to_radians().sin();
    }
    let length = x.hypot(y);
    let mut total = 0.0f64;
    for &(_, weight) in samples {
        total += weight;
    }
    if length <= EPS || total <= EPS {
        return (0.0, 0.0);
    }
    (normalize_hue(y.atan2(x).to_degrees()), length / total)
}

/// Interpolates lightness and chroma linearly and hue along the short arc.
fn mix_lch(first: Lch, second: Lch, amount: f64) -> Lch {
    let amount = clamp(amount, 0.0, 1.0);
    let hue = normalize_hue(first.hue + hue_delta(first.hue, second.hue) * amount);
    Lch {
        lightness: first.lightness + (second.lightness - first.lightness) * amount,
        chroma: first.chroma + (second.chroma - first.chroma) * amount,
        hue,
    }
}

/// Formats an 8-bit sRGB color as lowercase `#rrggbb`.
pub fn hex_rgb(rgb: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
}

fn round_digits(value: f64, digits: i32) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let factor = 10f64.powi(digits);
    py_round(value * factor) / factor
}

// --- Extraction ------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct Sample {
    rgb: [u8; 3],
    lab: [f64; 3],
    weight: f64,
}

struct CandidateSet {
    samples: Vec<Sample>,
    coverage: f64,
    visible: usize,
}

#[derive(Debug, Clone, Copy)]
struct Representative {
    rgb: [u8; 3],
    lch: Lch,
    share: f64,
}

#[inline]
fn quantize_u8(value: f64) -> u8 {
    clamp(py_round(clamp(value, 0.0, 255.0)), 0.0, 255.0) as u8
}

/// Target dimensions of the analysis image for a given `sample_size`.
fn target_dimensions(width: u32, height: u32, sample_size: u32) -> (u32, u32) {
    let max_dim = width.max(height) as f64;
    let scale = (sample_size as f64 / max_dim).min(1.0);
    let tw = (py_round(width as f64 * scale).max(1.0) as u32).clamp(1, width.max(1));
    let th = (py_round(height as f64 * scale).max(1.0) as u32).clamp(1, height.max(1));
    (tw, th)
}

/// Deterministic premultiplied-alpha area (box) downsampler.
///
/// The reference engine premultiplies each channel with alpha using
/// `ImageChops.multiply` (which truncates `channel * alpha / 255` to 8 bits),
/// resizes with LANCZOS and keeps an 8-bit intermediate. This function mirrors
/// that structure with exact area weights instead of the Lanczos kernel:
/// truncating premultiply, horizontal pass (quantized to 8 bits like Pillow's
/// intermediate image), vertical pass, then the same un-premultiply/clamp
/// rules as the reference. `target_width` and `target_height` must not exceed
/// the source dimensions.
fn resample_area(image: &RgbaImage, target_width: u32, target_height: u32) -> Vec<[u8; 4]> {
    let w = image.width();
    let h = image.height();
    let src = image.data();
    let src_w = w as usize;
    let tw = target_width as usize;
    let th = target_height as usize;
    let sx = w as f64 / target_width as f64;
    let sy = h as f64 / target_height as f64;

    // Horizontal spans: for each target column, the (source column, weight)
    // pairs covering it. A source column is visited at most once per target
    // column (plus the boundary columns), so this is O(width + target_width).
    let span_capacity = src_w.saturating_add(tw.saturating_mul(2)).saturating_add(4);
    let mut h_spans: Vec<(usize, f64)> = Vec::with_capacity(span_capacity);
    let mut h_bounds: Vec<usize> = Vec::with_capacity(tw + 1);
    for i in 0..tw {
        h_bounds.push(h_spans.len());
        let left = (i as f64 * sx).min(w as f64);
        let right = (((i + 1) as f64) * sx).min(w as f64);
        let denom = right - left;
        if denom <= 0.0 {
            // Unreachable for target_width <= width; keep one valid pixel so
            // no later indexing can go out of bounds.
            h_spans.push(((left.floor() as usize).min(src_w.saturating_sub(1)), 1.0));
            continue;
        }
        let mut k = left.floor() as usize;
        while k < src_w {
            let kf = k as f64;
            let lo = left.max(kf);
            let hi = right.min(kf + 1.0);
            if hi > lo {
                h_spans.push((k, (hi - lo) / denom));
            }
            if kf + 1.0 >= right {
                break;
            }
            k += 1;
        }
    }
    h_bounds.push(h_spans.len());

    let row_len = tw * 4;
    let mut accum = vec![0.0f64; th.saturating_mul(row_len)];
    let mut row = vec![0u8; row_len];

    for y in 0..h as usize {
        let row_base = y * src_w * 4;
        // Pass 1: horizontal area average of premultiplied RGBA for this row.
        for i in 0..tw {
            let mut r = 0.0f64;
            let mut g = 0.0f64;
            let mut b = 0.0f64;
            let mut a = 0.0f64;
            for &(k, weight) in &h_spans[h_bounds[i]..h_bounds[i + 1]] {
                let p = row_base + k * 4;
                // Pillow's ImageChops.multiply truncates r*a/255 to 8 bits
                // before resampling; mirror that so alpha handling matches.
                let alpha = src[p + 3] as u32;
                a += alpha as f64 * weight;
                r += ((src[p] as u32 * alpha) / 255) as f64 * weight;
                g += ((src[p + 1] as u32 * alpha) / 255) as f64 * weight;
                b += ((src[p + 2] as u32 * alpha) / 255) as f64 * weight;
            }
            let dst = i * 4;
            row[dst] = quantize_u8(r);
            row[dst + 1] = quantize_u8(g);
            row[dst + 2] = quantize_u8(b);
            row[dst + 3] = quantize_u8(a);
        }

        // Pass 2: distribute this horizontally-resampled row over the target
        // rows it overlaps, weighted by vertical overlap. Because sy >= 1 a
        // source row overlaps at most two target rows; the +-1 margin absorbs
        // floating-point boundary error.
        let yf = y as f64;
        let y_next = (y + 1) as f64;
        let j0 = ((yf / sy).floor() as usize).min(th - 1);
        let j_lo = j0.saturating_sub(1);
        let j_hi = (j0 + 2).min(th - 1);
        for j in j_lo..=j_hi {
            let top = j as f64 * sy;
            let bottom = (j + 1) as f64 * sy;
            let lo = yf.max(top);
            let hi = y_next.min(bottom);
            if hi <= lo {
                continue;
            }
            let weight = (hi - lo) / sy;
            let base = j * row_len;
            let acc_slice = &mut accum[base..base + row_len];
            for (acc, &value) in acc_slice.iter_mut().zip(row.iter()) {
                *acc += value as f64 * weight;
            }
        }
    }

    // Un-premultiply and apply the alpha cutoff, exactly like the reference.
    let mut pixels = vec![[0u8; 4]; tw * th];
    for (idx, pixel) in pixels.iter_mut().enumerate() {
        let base = idx * 4;
        let a = quantize_u8(accum[base + 3]);
        if a < ALPHA_CUTOFF {
            *pixel = [0, 0, 0, 0];
            continue;
        }
        let af = a as f64;
        let pr = quantize_u8(accum[base]) as f64;
        let pg = quantize_u8(accum[base + 1]) as f64;
        let pb = quantize_u8(accum[base + 2]) as f64;
        *pixel = [
            quantize_u8(pr * 255.0 / af),
            quantize_u8(pg * 255.0 / af),
            quantize_u8(pb * 255.0 / af),
            a,
        ];
    }
    pixels
}

/// Returns the downsampled straight-RGBA pixel list and its dimensions.
fn downsample_rgba(image: &RgbaImage, sample_size: u32) -> (Vec<[u8; 4]>, u32, u32) {
    let (tw, th) = target_dimensions(image.width(), image.height(), sample_size);
    if tw == image.width() && th == image.height() {
        let pixels = image.data().as_chunks::<4>().0.to_vec();
        return (pixels, tw, th);
    }
    (resample_area(image, tw, th), tw, th)
}

/// Quantizes visible pixels into a 6-bit sRGB grid (weighted by alpha) and
/// converts the strongest bins to OKLab samples.
fn build_candidates<I>(pixels: I) -> Option<CandidateSet>
where
    I: IntoIterator<Item = [u8; 4]>,
{
    let mut bins: Option<Vec<[f64; 4]>> = None;
    let mut total_weight = 0.0f64;
    let mut visible: usize = 0;

    for px in pixels {
        let alpha = px[3];
        if alpha < ALPHA_CUTOFF {
            continue;
        }
        let weight = alpha as f64 / 255.0;
        visible += 1;
        total_weight += weight;
        let key = (((px[0] >> 2) as usize) << 12)
            | (((px[1] >> 2) as usize) << 6)
            | ((px[2] >> 2) as usize);
        let table = bins.get_or_insert_with(|| vec![[0.0f64; 4]; BIN_COUNT]);
        let bucket = &mut table[key];
        bucket[0] += weight;
        bucket[1] += px[0] as f64 * weight;
        bucket[2] += px[1] as f64 * weight;
        bucket[3] += px[2] as f64 * weight;
    }

    let table = bins?;

    let mut samples: Vec<Sample> = Vec::new();
    for bucket in &table {
        let weight = bucket[0];
        if weight <= 0.0 {
            continue;
        }
        let rgb = [
            clamp(py_round(bucket[1] / weight), 0.0, 255.0) as u8,
            clamp(py_round(bucket[2] / weight), 0.0, 255.0) as u8,
            clamp(py_round(bucket[3] / weight), 0.0, 255.0) as u8,
        ];
        samples.push(Sample {
            rgb,
            lab: [0.0; 3],
            weight,
        });
    }

    // Sort by (-weight, rgb), mirroring the reference so truncation keeps
    // the same candidates deterministically.
    samples.sort_by(|a, b| {
        b.weight
            .total_cmp(&a.weight)
            .then_with(|| a.rgb.cmp(&b.rgb))
    });

    let coverage = if samples.len() > MAX_CANDIDATES {
        let covered: f64 = samples[..MAX_CANDIDATES].iter().map(|s| s.weight).sum();
        samples.truncate(MAX_CANDIDATES);
        covered / total_weight
    } else {
        1.0
    };

    for sample in &mut samples {
        sample.lab = rgb8_to_oklab(sample.rgb);
    }

    Some(CandidateSet {
        samples,
        coverage,
        visible,
    })
}

/// Builds candidates for an image, resampling it to `sample_size` first when
/// needed. Falls back to the source pixels if downsampling erased every
/// visible pixel, so `None` means "no pixel with alpha >= 8 in the source".
fn build_candidates_for_image(image: &RgbaImage, sample_size: u32) -> Option<CandidateSet> {
    let (tw, th) = target_dimensions(image.width(), image.height(), sample_size);
    let source_iter = || image.data().as_chunks::<4>().0.iter().copied();
    if tw == image.width() && th == image.height() {
        return build_candidates(source_iter());
    }
    let (pixels, _, _) = downsample_rgba(image, sample_size);
    if let Some(candidates) = build_candidates(pixels) {
        return Some(candidates);
    }
    build_candidates(source_iter())
}

fn weighted_centroid(cluster: &[usize], samples: &[Sample]) -> [f64; 3] {
    let mut total = 0.0f64;
    for &index in cluster {
        total += samples[index].weight;
    }
    let total = if total == 0.0 { 1.0 } else { total };
    let mut sums = [0.0f64; 3];
    for &index in cluster {
        let sample = &samples[index];
        sums[0] += sample.lab[0] * sample.weight;
        sums[1] += sample.lab[1] * sample.weight;
        sums[2] += sample.lab[2] * sample.weight;
    }
    [sums[0] / total, sums[1] / total, sums[2] / total]
}

/// Deterministic weighted k-means++ clustering. Returns non-empty clusters
/// as index lists into `samples`.
fn cluster(samples: &[Sample], count: usize) -> Vec<Vec<usize>> {
    let count = count.max(1);
    if samples.len() <= count {
        return (0..samples.len()).map(|index| vec![index]).collect();
    }

    let mut seeds: Vec<[f64; 3]> = vec![samples[0].lab];
    let mut nearest: Vec<f64> = samples
        .iter()
        .map(|sample| lab_distance(sample.lab, seeds[0]))
        .collect();

    while seeds.len() < count {
        let mut best_index: Option<usize> = None;
        let mut best_score = -1.0f64;
        for (index, sample) in samples.iter().enumerate() {
            let score = sample.weight.sqrt() * nearest[index] * nearest[index];
            if score > best_score {
                best_score = score;
                best_index = Some(index);
            }
        }
        let Some(chosen_index) = best_index else {
            break;
        };
        if best_score <= 1e-12 {
            break;
        }
        let chosen = samples[chosen_index].lab;
        seeds.push(chosen);
        for (index, sample) in samples.iter().enumerate() {
            let distance = lab_distance(sample.lab, chosen);
            if distance < nearest[index] {
                nearest[index] = distance;
            }
        }
    }

    let mut assignments: Vec<isize> = vec![-1; samples.len()];
    for _ in 0..KMEANS_ITERATIONS {
        let mut changed = false;
        let mut clusters: Vec<Vec<usize>> = vec![Vec::new(); seeds.len()];
        for (index, sample) in samples.iter().enumerate() {
            let mut closest = 0usize;
            let mut best = lab_distance(sample.lab, seeds[0]);
            for (seed_index, seed) in seeds.iter().enumerate().skip(1) {
                let distance = lab_distance(sample.lab, *seed);
                if distance < best {
                    best = distance;
                    closest = seed_index;
                }
            }
            if assignments[index] != closest as isize {
                assignments[index] = closest as isize;
                changed = true;
            }
            clusters[closest].push(index);
        }
        if !changed {
            break;
        }
        for (seed_index, members) in clusters.iter().enumerate() {
            if !members.is_empty() {
                seeds[seed_index] = weighted_centroid(members, samples);
            }
        }
    }

    let mut clusters: Vec<Vec<usize>> = vec![Vec::new(); seeds.len()];
    for (index, &assignment) in assignments.iter().enumerate() {
        if assignment >= 0 && (assignment as usize) < clusters.len() {
            clusters[assignment as usize].push(index);
        }
    }
    clusters.into_iter().filter(|c| !c.is_empty()).collect()
}

/// Picks the real sample nearest the weighted centroid, preferring
/// well-supported bins and then the smaller RGB on ties.
fn medoid(cluster: &[usize], samples: &[Sample]) -> usize {
    let center = weighted_centroid(cluster, samples);
    let mut best = cluster[0];
    for &index in &cluster[1..] {
        let candidate = &samples[index];
        let incumbent = &samples[best];
        let ordering = lab_distance(candidate.lab, center)
            .total_cmp(&lab_distance(incumbent.lab, center))
            .then_with(|| incumbent.weight.total_cmp(&candidate.weight))
            .then_with(|| candidate.rgb.cmp(&incumbent.rgb));
        if ordering == Ordering::Less {
            best = index;
        }
    }
    best
}

fn cluster_weight(cluster: &[usize], samples: &[Sample]) -> f64 {
    let mut total = 0.0f64;
    for &index in cluster {
        total += samples[index].weight;
    }
    total
}

/// Merges clusters into final representatives (medoids within
/// `MERGE_DISTANCE` collapse into the better-supported one), normalizes
/// shares over the kept representatives and sorts by `(-share, rgb)`.
fn extract_representatives(samples: &[Sample], count: usize) -> Vec<Representative> {
    let count = count.max(1);
    let mut clusters = cluster(samples, count);
    // Python's sort is stable; clusters keep seed order on weight ties.
    clusters.sort_by(|a, b| cluster_weight(b, samples).total_cmp(&cluster_weight(a, samples)));

    let mut merged: Vec<(Sample, f64)> = Vec::new();
    for members in &clusters {
        let rep = samples[medoid(members, samples)];
        let weight = cluster_weight(members, samples);
        let mut matched: Option<usize> = None;
        for (index, (existing, _)) in merged.iter().enumerate() {
            if lab_distance(rep.lab, existing.lab) < MERGE_DISTANCE {
                matched = Some(index);
                break;
            }
        }
        match matched {
            None => merged.push((rep, weight)),
            Some(index) => {
                let (mut existing, existing_weight) = merged[index];
                let total = existing_weight + weight;
                // Keep the better supported real sample as the representative.
                if weight > existing_weight {
                    existing = rep;
                }
                merged[index] = (existing, total);
            }
        }
    }

    merged.truncate(count);
    let mut total_weight = 0.0f64;
    for &(_, weight) in &merged {
        total_weight += weight;
    }
    if total_weight == 0.0 {
        total_weight = 1.0;
    }

    let mut representatives: Vec<Representative> = merged
        .into_iter()
        .map(|(rep, weight)| Representative {
            rgb: rep.rgb,
            lch: rgb8_to_oklch(rep.rgb),
            share: weight / total_weight,
        })
        .collect();
    representatives.sort_by(|a, b| b.share.total_cmp(&a.share).then_with(|| a.rgb.cmp(&b.rgb)));
    representatives
}

// --- Stylize ---------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct StyledColor {
    final_lch: Lch,
    rgb: [u8; 3],
    share: f64,
    source_rgb: [u8; 3],
}

/// Weighted circular mean of the hues of chromatic colors, weighted by share
/// and chroma. Returns `(hue, resultant_length)`.
fn ambient_hue(colors: &[(Lch, f64)]) -> (f64, f64) {
    let samples: Vec<(f64, f64)> = colors
        .iter()
        .filter(|(color, _)| color.chroma >= CHROMATIC_THRESHOLD)
        .map(|(color, share)| (color.hue, share * color.chroma.min(0.2)))
        .collect();
    circular_hue_mean(&samples)
}

/// Applies the Monet-style treatment to `(source_rgb, source_oklch, share)`
/// colors, preserving list order.
fn stylize(colors: &[([u8; 3], Lch, f64)], strength: f64) -> Vec<StyledColor> {
    let strength = clamp(strength, 0.0, 1.0);
    let chromatic: Vec<(Lch, f64)> = colors
        .iter()
        .filter(|(_, color, _)| color.chroma >= CHROMATIC_THRESHOLD)
        .map(|(_, color, share)| (*color, *share))
        .collect();
    let (hue_anchor, anchor_strength) = ambient_hue(&chromatic);

    // Local hue pull: each chromatic color leans toward nearby chromatic
    // colors in the same picture, capped at MAX_HUE_PULL degrees.
    let mut target_hues: Vec<f64> = Vec::with_capacity(colors.len());
    for (index, (_, color, _)) in colors.iter().enumerate() {
        if color.chroma < CHROMATIC_THRESHOLD {
            target_hues.push(hue_anchor);
            continue;
        }
        let mut numerator = 0.0f64;
        let mut denominator = 0.0f64;
        for (other_index, (_, other, other_share)) in colors.iter().enumerate() {
            if other_index == index || other.chroma < 0.03 {
                continue;
            }
            let delta = hue_delta(color.hue, other.hue);
            if delta.abs() <= NEIGHBOR_WINDOW {
                let weight = other_share * other.chroma;
                numerator += delta * weight;
                denominator += weight;
            }
        }
        let pull = if denominator != 0.0 {
            clamp(
                0.55 * (numerator / denominator),
                -MAX_HUE_PULL,
                MAX_HUE_PULL,
            )
        } else {
            0.0
        };
        target_hues.push(normalize_hue(color.hue + pull));
    }

    let mut targets: Vec<Lch> = Vec::with_capacity(colors.len());
    for (index, (_, color, share)) in colors.iter().enumerate() {
        if color.chroma < CHROMATIC_THRESHOLD {
            if anchor_strength > 0.01 {
                let chroma = color.chroma + (NEUTRAL_CHROMA - color.chroma) * 0.6;
                targets.push(Lch {
                    lightness: 0.58 + (color.lightness - 0.58) * 0.62,
                    chroma: chroma.max(0.0),
                    hue: hue_anchor,
                });
            } else {
                // A truly neutral picture stays neutral; inventing a hue here
                // would make every grayscale image look tinted.
                targets.push(Lch {
                    lightness: 0.58 + (color.lightness - 0.58) * 0.62,
                    chroma: color.chroma,
                    hue: color.hue,
                });
            }
        } else {
            // Soft-shoulder compression: low chroma is almost untouched while
            // very vivid colors are pulled back toward pigment-like chroma.
            let mut chroma = CHROMA_CAP.min(color.chroma / (1.0 + 2.0 * color.chroma));

            // Near-complementary pairs at high chroma are the harshest
            // combinations. Ease the less prominent member back instead of
            // rotating either hue into a different family.
            for (other_index, (_, other, other_share)) in colors.iter().enumerate() {
                if other_index == index || other.chroma < 0.08 || color.chroma < 0.08 {
                    continue;
                }
                let separation = hue_delta(color.hue, other.hue).abs();
                if (separation - 180.0).abs() <= 25.0 {
                    let salience = share * color.chroma;
                    let other_salience = other_share * other.chroma;
                    if salience <= other_salience {
                        chroma *= 0.82;
                        break;
                    }
                }
            }

            targets.push(Lch {
                lightness: 0.58 + (color.lightness - 0.58) * 0.62,
                chroma,
                hue: target_hues[index],
            });
        }
    }

    let mut styled: Vec<StyledColor> = Vec::with_capacity(colors.len());
    for (index, (source_rgb, color, share)) in colors.iter().enumerate() {
        let target = targets[index];
        let final_lch = if strength <= 0.0 {
            *color
        } else if strength >= 1.0 {
            target
        } else if color.chroma < 1e-6 {
            // Hue is undefined for an exact gray. Traveling along a hue arc
            // would be meaningless, so use the target hue directly while
            // chroma grows from zero.
            Lch {
                lightness: color.lightness + (target.lightness - color.lightness) * strength,
                chroma: target.chroma * strength,
                hue: target.hue,
            }
        } else {
            let mut mixed = mix_lch(*color, target, strength);
            if color.chroma < CHROMATIC_THRESHOLD {
                // Keep the anchor hue selected by the scene rather than
                // interpolating away from an arbitrary gray hue of zero.
                mixed = Lch {
                    lightness: mixed.lightness,
                    chroma: mixed.chroma,
                    hue: target.hue,
                };
            }
            mixed
        };

        let rgb = oklch_to_rgb8(final_lch.lightness, final_lch.chroma, final_lch.hue);
        styled.push(StyledColor {
            final_lch,
            rgb,
            share: *share,
            source_rgb: *source_rgb,
        });
    }
    styled
}

// --- Theme generation ------------------------------------------------------

fn make_token(rgb: [u8; 3], alpha: f64) -> ThemeToken {
    ThemeToken {
        rgb,
        alpha: round_digits(alpha, 4) as f32,
        hex: hex_rgb(rgb),
    }
}

/// Moves lightness until the quantized color meets a contrast floor against
/// every background. Mirrors the reference's two-stage search (chromatic
/// walk, then a near-neutral walk at chroma 0).
fn ensure(color: Lch, backgrounds: &[[u8; 3]], ratio: f64, lighter: bool) -> [u8; 3] {
    let direction = if lighter { 1.0 } else { -1.0 };
    let mut lightness = color.lightness;
    for _ in 0..140 {
        let rgb = oklch_to_rgb8(lightness, color.chroma, color.hue);
        if backgrounds
            .iter()
            .all(|&bg| contrast_ratio(rgb, bg) >= ratio)
        {
            return rgb;
        }
        let next = lightness + direction * 0.005;
        if next > 0.995 || next < 0.025 {
            break;
        }
        lightness = next;
    }

    // Chroma can make a very light or dark target impossible to keep in
    // gamut. Contrast wins; a near-neutral at the needed lightness is still
    // on-hue.
    let mut lightness = if lighter { 0.99 } else { 0.04 };
    for _ in 0..20 {
        let rgb = oklch_to_rgb8(lightness, 0.0, color.hue);
        if backgrounds
            .iter()
            .all(|&bg| contrast_ratio(rgb, bg) >= ratio)
        {
            return rgb;
        }
        let next = clamp(lightness + direction * 0.005, 0.02, 1.0);
        if next == lightness {
            break;
        }
        lightness = next;
    }

    // Only reachable for a floor that even pure white/black cannot satisfy
    // (not possible on this theme's dark surfaces). Keep a valid color.
    if lighter {
        [255, 255, 255]
    } else {
        [0, 0, 0]
    }
}

/// Picks the most usable chromatic representative for the primary accent.
fn choose_primary(colors: &[StyledColor]) -> Option<usize> {
    let mut best_index: Option<usize> = None;
    let mut best_score = -1.0f64;
    for (index, color) in colors.iter().enumerate() {
        if color.final_lch.chroma < 0.03 {
            continue;
        }
        let tone_weight = color.share.max(0.002).sqrt();
        let chroma_weight = color.final_lch.chroma.min(0.2).powf(0.6);
        // Extremely dark or light samples make poor interface accents even
        // if they are colorful. This is a preference, not a hard exclusion.
        let usability = 1.0 - 0.45 * (color.final_lch.lightness - 0.58).abs();
        let score = tone_weight * chroma_weight * usability;
        if score > best_score {
            best_index = Some(index);
            best_score = score;
        }
    }
    best_index
}

/// Picks an unused chromatic representative by share, chroma and hue
/// distance from already-assigned roles.
fn pick_by_hue(
    colors: &[StyledColor],
    used: &[bool],
    forbidden: &[f64],
    min_distance: f64,
    prefer_angle: Option<f64>,
) -> Option<usize> {
    let mut best_index: Option<usize> = None;
    let mut best_score = -1.0f64;
    for (index, color) in colors.iter().enumerate() {
        if used.get(index).copied().unwrap_or(false) || color.final_lch.chroma < 0.03 {
            continue;
        }
        if forbidden
            .iter()
            .any(|&hue| hue_delta(color.final_lch.hue, hue).abs() < min_distance)
        {
            continue;
        }
        let mut score = color.share.max(0.002).powf(0.3) * color.final_lch.chroma.powf(0.5);
        if let Some(angle) = prefer_angle {
            let proximity = (1.0 - hue_delta(color.final_lch.hue, angle).abs() / 90.0).max(0.0);
            score *= 0.65 + 0.7 * proximity;
        }
        if score > best_score {
            best_index = Some(index);
            best_score = score;
        }
    }
    best_index
}

struct ThemeMetrics {
    ambient_hue: f64,
    ambient_strength: f64,
    primary_contrast: f64,
    accent_contrast: f64,
    text_contrast: f64,
    secondary_text_contrast: f64,
    border_contrast: f64,
}

fn min_contrast(rgb: [u8; 3], backgrounds: &[[u8; 3]]) -> f64 {
    let mut best = f64::INFINITY;
    for &bg in backgrounds {
        let ratio = contrast_ratio(rgb, bg);
        if ratio < best {
            best = ratio;
        }
    }
    best
}

/// Builds the complete dark theme from stylized scene colors.
fn generate_theme(colors: &[StyledColor]) -> Option<(BTreeMap<String, ThemeToken>, ThemeMetrics)> {
    if colors.is_empty() {
        return None;
    }

    let ambient_samples: Vec<(Lch, f64)> = colors
        .iter()
        .map(|color| (color.final_lch, color.share))
        .collect();
    let (hue, hue_strength) = ambient_hue(&ambient_samples);
    let mut chromatic_chroma = 0.0f64;
    for color in colors {
        if color.final_lch.chroma >= CHROMATIC_THRESHOLD {
            chromatic_chroma += color.final_lch.chroma * color.share;
        }
    }
    let has_tint = hue_strength > 0.02;
    let tint = if has_tint {
        (0.006 + chromatic_chroma * 0.04).min(0.022)
    } else {
        0.0
    };

    let surface = |lightness: f64, chroma: f64| {
        oklch_to_rgb8(lightness, if has_tint { chroma } else { 0.0 }, hue)
    };

    let background_rgb = surface(0.160, tint * 0.60);
    let surface_rgb = surface(0.195, tint * 0.80);
    let variant_rgb = surface(0.222, tint * 1.00);
    let elevated_rgb = surface(0.248, tint * 1.05);
    let hover_rgb = surface(0.240, tint * 1.15);
    let active_rgb = surface(0.268, tint * 1.25);

    let surfaces = [
        background_rgb,
        surface_rgb,
        variant_rgb,
        elevated_rgb,
        hover_rgb,
        active_rgb,
    ];
    let text_bgs = [
        surface_rgb,
        variant_rgb,
        elevated_rgb,
        hover_rgb,
        active_rgb,
    ];

    let text_hue = if has_tint { hue } else { 0.0 };
    let text_rgb = ensure(
        Lch {
            lightness: 0.955,
            chroma: if has_tint { 0.006 } else { 0.0 },
            hue: text_hue,
        },
        &text_bgs,
        TEXT_RATIO,
        true,
    );
    let text_secondary_rgb = ensure(
        Lch {
            lightness: 0.815,
            chroma: if has_tint { 0.011 } else { 0.0 },
            hue: text_hue,
        },
        &text_bgs,
        SECONDARY_TEXT_RATIO,
        true,
    );
    let muted_rgb = ensure(
        Lch {
            lightness: 0.700,
            chroma: if has_tint { 0.014 } else { 0.0 },
            hue: text_hue,
        },
        &text_bgs,
        SECONDARY_TEXT_RATIO,
        true,
    );
    let border_rgb = ensure(
        Lch {
            lightness: 0.440,
            chroma: if has_tint {
                (tint * 1.8 + 0.008).min(0.03)
            } else {
                0.0
            },
            hue: text_hue,
        },
        &[variant_rgb, elevated_rgb, hover_rgb],
        BORDER_RATIO,
        true,
    );
    let strong_rgb = ensure(
        Lch {
            lightness: 0.540,
            chroma: if has_tint {
                (tint * 1.8 + 0.008).min(0.035)
            } else {
                0.0
            },
            hue: text_hue,
        },
        &[variant_rgb, elevated_rgb, active_rgb],
        BORDER_RATIO + 0.5,
        true,
    );

    let mut used = vec![false; colors.len()];

    let (primary_hue, primary_chroma) = match choose_primary(colors) {
        Some(index) => {
            let seed = colors[index];
            used[index] = true;
            (
                seed.final_lch.hue,
                clamp(seed.final_lch.chroma * 0.95, 0.06, 0.16),
            )
        }
        None => {
            if has_tint {
                (hue, 0.065)
            } else {
                (20.0, 0.0)
            }
        }
    };
    let primary_rgb = ensure(
        Lch {
            lightness: 0.735,
            chroma: primary_chroma,
            hue: primary_hue,
        },
        &surfaces,
        ACCENT_RATIO,
        true,
    );

    let secondary_index = pick_by_hue(
        colors,
        &used,
        &[primary_hue],
        20.0,
        Some(primary_hue + 35.0),
    );
    let (secondary_hue, secondary_chroma) = match secondary_index {
        Some(index) => {
            let seed = colors[index];
            used[index] = true;
            (
                seed.final_lch.hue,
                clamp(seed.final_lch.chroma * 0.82, 0.042, 0.115),
            )
        }
        None => {
            let hue = normalize_hue(primary_hue + 30.0);
            let chroma = if has_tint {
                (primary_chroma * 0.62).max(0.04)
            } else {
                0.0
            };
            (hue, chroma)
        }
    };
    let secondary_rgb = ensure(
        Lch {
            lightness: 0.775,
            chroma: secondary_chroma,
            hue: secondary_hue,
        },
        &surfaces,
        ACCENT_RATIO,
        true,
    );

    let tertiary_index = pick_by_hue(
        colors,
        &used,
        &[primary_hue, secondary_hue],
        40.0,
        Some(normalize_hue(primary_hue + 140.0)),
    );
    let (tertiary_hue, tertiary_chroma) = match tertiary_index {
        Some(index) => {
            let seed = colors[index];
            used[index] = true;
            (
                seed.final_lch.hue,
                clamp(seed.final_lch.chroma * 0.88, 0.042, 0.12),
            )
        }
        None => {
            let hue = normalize_hue(primary_hue + 145.0);
            let chroma = if has_tint {
                (primary_chroma * 0.67).max(0.045)
            } else {
                0.0
            };
            (hue, chroma)
        }
    };
    let tertiary_rgb = ensure(
        Lch {
            lightness: 0.765,
            chroma: tertiary_chroma,
            hue: tertiary_hue,
        },
        &surfaces,
        ACCENT_RATIO,
        true,
    );

    let accent_index = pick_by_hue(
        colors,
        &used,
        &[primary_hue, secondary_hue, tertiary_hue],
        28.0,
        None,
    );
    let (accent_hue, accent_chroma) = match accent_index {
        Some(index) => {
            let seed = colors[index];
            (
                seed.final_lch.hue,
                clamp(seed.final_lch.chroma, 0.07, 0.175),
            )
        }
        None => {
            // Pick the largest remaining hue gap instead of reusing a hue that
            // already belongs to another role; two roles must not look
            // identical.
            let candidates = [
                normalize_hue(primary_hue + 90.0),
                normalize_hue(primary_hue + 180.0),
                normalize_hue(primary_hue + 270.0),
            ];
            let others = [primary_hue, secondary_hue, tertiary_hue];
            let mut accent_hue = candidates[0];
            let mut best_gap = f64::NEG_INFINITY;
            for &candidate in &candidates {
                let mut gap = f64::INFINITY;
                for &other in &others {
                    let distance = hue_delta(candidate, other).abs();
                    if distance < gap {
                        gap = distance;
                    }
                }
                if gap > best_gap {
                    best_gap = gap;
                    accent_hue = candidate;
                }
            }
            let chroma = if has_tint {
                clamp(primary_chroma + 0.015, 0.07, 0.16)
            } else {
                0.0
            };
            (accent_hue, chroma)
        }
    };
    let accent_rgb = ensure(
        Lch {
            lightness: 0.790,
            chroma: accent_chroma,
            hue: accent_hue,
        },
        &surfaces,
        ACCENT_RATIO,
        true,
    );

    // Filled accent controls need readable text on top, chosen from the same
    // hue family rather than a generic black.
    let on_primary_rgb = ensure(
        Lch {
            lightness: 0.155,
            chroma: if has_tint { 0.016 } else { 0.0 },
            hue: primary_hue,
        },
        &[primary_rgb],
        ACCENT_RATIO,
        false,
    );
    let on_accent_rgb = ensure(
        Lch {
            lightness: 0.155,
            chroma: if has_tint { 0.016 } else { 0.0 },
            hue: accent_hue,
        },
        &[accent_rgb],
        ACCENT_RATIO,
        false,
    );

    let mut status: [([u8; 3], &str); 4] = [([0; 3], ""); 4];
    for (slot, &(name, anchor_hue, anchor_chroma)) in STATUS_ANCHORS.iter().enumerate() {
        let shift = if has_tint {
            clamp(hue_delta(anchor_hue, hue) * 0.16, -6.0, 6.0)
        } else {
            0.0
        };
        let status_hue = normalize_hue(anchor_hue + shift);
        // Pull chroma toward the scene by a small fraction. This ties status
        // colors to the scene without making an error look like success.
        let chroma = anchor_chroma * (0.92 + 0.08 * (chromatic_chroma / 0.12).min(1.0));
        let rgb = ensure(
            Lch {
                lightness: 0.750,
                chroma,
                hue: status_hue,
            },
            &surfaces,
            STATUS_RATIO,
            true,
        );
        status[slot] = (rgb, name);
    }
    let status_rgb = |wanted: &str| -> [u8; 3] {
        for &(rgb, name) in &status {
            if name == wanted {
                return rgb;
            }
        }
        [0, 0, 0]
    };

    let focus_chroma = if has_tint {
        (primary_chroma * 0.8).max(0.05)
    } else {
        0.0
    };
    let focus_rgb = ensure(
        Lch {
            lightness: 0.800,
            chroma: focus_chroma,
            hue: primary_hue,
        },
        &surfaces,
        3.0,
        true,
    );

    let mut tokens: BTreeMap<String, ThemeToken> = BTreeMap::new();
    let entries: [(&str, [u8; 3], f64); 23] = [
        ("background", background_rgb, 1.0),
        ("surface", surface_rgb, 1.0),
        ("surfaceVariant", variant_rgb, 1.0),
        ("surfaceElevated", elevated_rgb, 1.0),
        ("surfaceHover", hover_rgb, 1.0),
        ("surfaceActive", active_rgb, 1.0),
        ("primary", primary_rgb, 1.0),
        ("onPrimary", on_primary_rgb, 1.0),
        ("secondary", secondary_rgb, 1.0),
        ("tertiary", tertiary_rgb, 1.0),
        ("accent", accent_rgb, 1.0),
        ("onAccent", on_accent_rgb, 1.0),
        ("text", text_rgb, 1.0),
        ("textSecondary", text_secondary_rgb, 1.0),
        ("textMuted", muted_rgb, 1.0),
        ("border", border_rgb, 1.0),
        ("borderStrong", strong_rgb, 1.0),
        ("focus", focus_rgb, 1.0),
        ("success", status_rgb("success"), 1.0),
        ("warning", status_rgb("warning"), 1.0),
        ("error", status_rgb("error"), 1.0),
        ("info", status_rgb("info"), 1.0),
        ("scrim", [0, 0, 0], 0.55),
    ];
    for (key, rgb, alpha) in entries {
        tokens.insert(key.to_owned(), make_token(rgb, alpha));
    }

    let metrics = ThemeMetrics {
        ambient_hue: round_digits(hue, 3),
        ambient_strength: round_digits(hue_strength, 4),
        primary_contrast: round_digits(min_contrast(primary_rgb, &surfaces), 3),
        accent_contrast: round_digits(min_contrast(accent_rgb, &surfaces), 3),
        text_contrast: round_digits(min_contrast(text_rgb, &text_bgs), 3),
        secondary_text_contrast: round_digits(min_contrast(text_secondary_rgb, &text_bgs), 3),
        border_contrast: round_digits(min_contrast(border_rgb, &[variant_rgb, elevated_rgb]), 3),
    };

    Some((tokens, metrics))
}

// --- Entry points ----------------------------------------------------------

/// Extracts a complete Monet-style dark theme from `image`.
///
/// Returns `None` only when the image has no pixels with `alpha >= 8`.
/// Output is deterministic for a given image and option set.
pub fn extract_theme(image: &RgbaImage, options: &MonetOptions) -> Option<ThemePalette> {
    let strength = if options.strength.is_nan() {
        MonetOptions::default().strength as f64
    } else {
        clamp(options.strength as f64, 0.0, 1.0)
    };
    let count = options.representatives.clamp(1, 12);
    let sample_size = options.sample_size.clamp(64, 1024);

    let candidates = build_candidates_for_image(image, sample_size)?;
    let representatives = extract_representatives(&candidates.samples, count);
    if representatives.is_empty() {
        return None;
    }
    let source_colors: Vec<([u8; 3], Lch, f64)> = representatives
        .iter()
        .map(|rep| (rep.rgb, rep.lch, rep.share))
        .collect();
    let styled = stylize(&source_colors, strength);
    let (tokens, metrics) = generate_theme(&styled)?;

    let representative_extras = styled
        .iter()
        .map(|color| ThemeRepresentative {
            rgb: color.rgb,
            hex: hex_rgb(color.rgb),
            source_rgb: color.source_rgb,
            source_hex: hex_rgb(color.source_rgb),
            share: round_digits(color.share, 6) as f32,
            lightness: round_digits(color.final_lch.lightness, 4) as f32,
            chroma: round_digits(color.final_lch.chroma, 4) as f32,
            hue: round_digits(color.final_lch.hue, 2) as f32,
        })
        .collect();

    Some(ThemePalette {
        tokens,
        ambient_hue: metrics.ambient_hue as f32,
        ambient_strength: metrics.ambient_strength as f32,
        primary_contrast: metrics.primary_contrast as f32,
        accent_contrast: metrics.accent_contrast as f32,
        text_contrast: metrics.text_contrast as f32,
        secondary_text_contrast: metrics.secondary_text_contrast as f32,
        border_contrast: metrics.border_contrast as f32,
        representatives: representative_extras,
        sampled_pixels: candidates.visible,
        coverage: round_digits(candidates.coverage, 4) as f32,
    })
}

/// Convenience wrapper for [`extract_theme`] with [`MonetOptions::default`].
pub fn extract_theme_default(image: &RgbaImage) -> Option<ThemePalette> {
    extract_theme(image, &MonetOptions::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RgbaImage;

    // --- Helpers ----------------------------------------------------------

    fn rgba_image(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> RgbaImage {
        let mut data = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for y in 0..height {
            for x in 0..width {
                data.extend_from_slice(&pixel(x, y));
            }
        }
        RgbaImage::from_rgba(width, height, data).expect("valid test image")
    }

    fn solid(width: u32, height: u32, rgba: [u8; 4]) -> RgbaImage {
        rgba_image(width, height, |_, _| rgba)
    }

    fn gray_image() -> RgbaImage {
        solid(32, 32, [128, 128, 128, 255])
    }

    fn one_pixel_image() -> RgbaImage {
        solid(1, 1, [10, 120, 240, 255])
    }

    fn blue_image() -> RgbaImage {
        rgba_image(32, 32, |x, y| {
            if x < 4 && y < 4 {
                [250, 200, 20, 255]
            } else {
                [20, 60, 230, 255]
            }
        })
    }

    fn quad_image() -> RgbaImage {
        rgba_image(64, 64, |x, y| match (x < 32, y < 32) {
            (true, true) => [220, 50, 40, 255],
            (false, true) => [40, 170, 80, 255],
            (true, false) => [40, 90, 220, 255],
            (false, false) => [240, 200, 40, 255],
        })
    }

    fn alpha_image() -> RgbaImage {
        rgba_image(32, 32, |x, _| {
            if x < 8 {
                [10, 220, 200, 128]
            } else if x >= 24 {
                [220, 30, 160, 255]
            } else {
                [0, 0, 0, 0]
            }
        })
    }

    fn token_rgb(palette: &ThemePalette, key: &str) -> [u8; 3] {
        palette
            .token(key)
            .unwrap_or_else(|| panic!("missing token {key}"))
            .rgb
    }

    fn assert_hex(token: &ThemeToken, label: &str) {
        assert_eq!(token.hex.len(), 7, "{label}: hex length");
        assert!(token.hex.starts_with('#'), "{label}: hex prefix");
        let expected = format!(
            "{:02x}{:02x}{:02x}",
            token.rgb[0], token.rgb[1], token.rgb[2]
        );
        assert_eq!(&token.hex[1..], expected, "{label}: hex matches rgb");
        assert!(
            token.hex[1..]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{label}: lowercase hex digits"
        );
    }

    /// Verifies every structural and contrast guarantee of a palette.
    fn assert_palette_invariants(palette: &ThemePalette, label: &str) {
        assert_eq!(palette.tokens.len(), 23, "{label}: token count");
        let mut expected_keys: Vec<&str> = TOKEN_KEYS.to_vec();
        expected_keys.sort_unstable();
        let mut actual_keys: Vec<&str> = palette.tokens.keys().map(String::as_str).collect();
        actual_keys.sort_unstable();
        assert_eq!(actual_keys, expected_keys, "{label}: token keys");

        for (key, token) in &palette.tokens {
            assert_hex(token, &format!("{label}/{key}"));
            assert!(token.alpha.is_finite(), "{label}/{key}: finite alpha");
            assert!(
                (0.0..=1.0).contains(&token.alpha),
                "{label}/{key}: alpha in range, got {}",
                token.alpha
            );
            if key == "scrim" {
                assert_eq!(token.rgb, [0, 0, 0], "{label}: scrim rgb");
                assert!((token.alpha - 0.55).abs() < 1e-6, "{label}: scrim alpha");
            } else {
                assert_eq!(token.alpha, 1.0, "{label}/{key}: opaque");
            }
        }

        let surfaces = [
            token_rgb(palette, "background"),
            token_rgb(palette, "surface"),
            token_rgb(palette, "surfaceVariant"),
            token_rgb(palette, "surfaceElevated"),
            token_rgb(palette, "surfaceHover"),
            token_rgb(palette, "surfaceActive"),
        ];
        let text_bgs = [
            token_rgb(palette, "surface"),
            token_rgb(palette, "surfaceVariant"),
            token_rgb(palette, "surfaceElevated"),
            token_rgb(palette, "surfaceHover"),
            token_rgb(palette, "surfaceActive"),
        ];

        let eps = 1e-9;
        for &bg in &text_bgs {
            assert!(
                contrast_ratio(token_rgb(palette, "text"), bg) >= TEXT_RATIO - eps,
                "{label}: text contrast"
            );
            for key in ["textSecondary", "textMuted"] {
                assert!(
                    contrast_ratio(token_rgb(palette, key), bg) >= SECONDARY_TEXT_RATIO - eps,
                    "{label}: {key} contrast"
                );
            }
        }
        for key in ["primary", "secondary", "tertiary", "accent"] {
            for &bg in &surfaces {
                assert!(
                    contrast_ratio(token_rgb(palette, key), bg) >= ACCENT_RATIO - eps,
                    "{label}: {key} contrast on {bg:?}"
                );
            }
        }
        for key in ["success", "warning", "error", "info"] {
            for &bg in &surfaces {
                assert!(
                    contrast_ratio(token_rgb(palette, key), bg) >= STATUS_RATIO - eps,
                    "{label}: {key} contrast on {bg:?}"
                );
            }
        }
        assert!(
            contrast_ratio(
                token_rgb(palette, "onPrimary"),
                token_rgb(palette, "primary")
            ) >= ACCENT_RATIO - eps,
            "{label}: onPrimary contrast"
        );
        assert!(
            contrast_ratio(token_rgb(palette, "onAccent"), token_rgb(palette, "accent"))
                >= ACCENT_RATIO - eps,
            "{label}: onAccent contrast"
        );
        // Border roles are checked against the specific surfaces the engine
        // draws them on (mirroring the reference): border on variant,
        // elevated and hover; borderStrong on variant, elevated and active.
        for bg_key in ["surfaceVariant", "surfaceElevated", "surfaceHover"] {
            assert!(
                contrast_ratio(token_rgb(palette, "border"), token_rgb(palette, bg_key))
                    >= BORDER_RATIO - eps,
                "{label}: border contrast on {bg_key}"
            );
        }
        for bg_key in ["surfaceVariant", "surfaceElevated", "surfaceActive"] {
            assert!(
                contrast_ratio(
                    token_rgb(palette, "borderStrong"),
                    token_rgb(palette, bg_key)
                ) >= BORDER_RATIO + 0.5 - eps,
                "{label}: borderStrong contrast on {bg_key}"
            );
        }
        for &bg in &surfaces {
            assert!(
                contrast_ratio(token_rgb(palette, "focus"), bg) >= 3.0 - eps,
                "{label}: focus contrast"
            );
        }

        // Surfaces are ordered by lightness: background, surface, variant,
        // hover, elevated, active.
        let order = [
            "background",
            "surface",
            "surfaceVariant",
            "surfaceHover",
            "surfaceElevated",
            "surfaceActive",
        ];
        for pair in order.windows(2) {
            let a = relative_luminance(token_rgb(palette, pair[0]));
            let b = relative_luminance(token_rgb(palette, pair[1]));
            assert!(
                a < b,
                "{label}: {} should be darker than {}",
                pair[0],
                pair[1]
            );
        }

        // Metrics agree with the quantized token colors.
        let quantized_primary_min = min_contrast(token_rgb(palette, "primary"), &surfaces);
        assert!(
            (palette.primary_contrast as f64 - round_digits(quantized_primary_min, 3)).abs() < 1e-3,
            "{label}: primary_contrast metric"
        );
        let quantized_text_min = min_contrast(token_rgb(palette, "text"), &text_bgs);
        assert!(
            (palette.text_contrast as f64 - round_digits(quantized_text_min, 3)).abs() < 1e-3,
            "{label}: text_contrast metric"
        );
        assert!(palette.ambient_hue.is_finite());
        assert!(
            (0.0..360.0).contains(&palette.ambient_hue),
            "{label}: ambient hue range"
        );
        assert!(
            (0.0..=1.0 + 1e-4).contains(&palette.ambient_strength),
            "{label}: ambient strength range"
        );
        assert!(palette.sampled_pixels > 0, "{label}: sampled pixels");
        assert!(
            (0.0..=1.0 + 1e-6).contains(&palette.coverage),
            "{label}: coverage range"
        );

        // Representatives are valid, sorted and normalized.
        assert!(
            !palette.representatives.is_empty(),
            "{label}: reps nonempty"
        );
        assert!(palette.representatives.len() <= 12, "{label}: reps <= 12");
        let mut share_sum = 0.0f64;
        for rep in &palette.representatives {
            assert_eq!(rep.hex, hex_rgb(rep.rgb), "{label}: rep hex");
            assert_eq!(
                rep.source_hex,
                hex_rgb(rep.source_rgb),
                "{label}: rep source hex"
            );
            assert!(rep.share.is_finite() && (0.0..=1.0).contains(&rep.share));
            assert!(rep.lightness.is_finite() && (0.0..=1.0).contains(&rep.lightness));
            assert!(rep.chroma.is_finite() && rep.chroma >= 0.0);
            assert!(rep.hue.is_finite() && (0.0..360.0).contains(&rep.hue));
            share_sum += rep.share as f64;
        }
        assert!(
            (share_sum - 1.0).abs() < 1e-4,
            "{label}: shares sum to 1, got {share_sum}"
        );
        for pair in palette.representatives.windows(2) {
            // Shares are rounded to 6 decimals for display, so distinct exact
            // shares can tie after rounding; monotonicity must still hold.
            assert!(
                pair[0].share >= pair[1].share,
                "{label}: representatives sorted by descending share"
            );
        }
    }

    fn golden_one() -> [(&'static str, [u8; 3], f32, &'static str); 23] {
        [
            ("background", [11, 13, 17], 1.0, "#0b0d11"),
            ("surface", [18, 21, 26], 1.0, "#12151a"),
            ("surfaceVariant", [23, 27, 33], 1.0, "#171b21"),
            ("surfaceElevated", [29, 33, 40], 1.0, "#1d2128"),
            ("surfaceHover", [27, 32, 38], 1.0, "#1b2026"),
            ("surfaceActive", [33, 38, 46], 1.0, "#21262e"),
            ("primary", [109, 171, 255], 1.0, "#6dabff"),
            ("onPrimary", [8, 12, 19], 1.0, "#080c13"),
            ("secondary", [177, 173, 242], 1.0, "#b1adf2"),
            ("tertiary", [236, 156, 125], 1.0, "#ec9c7d"),
            ("accent", [22, 218, 164], 1.0, "#16daa4"),
            ("onAccent", [6, 14, 11], 1.0, "#060e0b"),
            ("text", [238, 240, 244], 1.0, "#eef0f4"),
            ("textSecondary", [190, 195, 202], 1.0, "#bec3ca"),
            ("textMuted", [153, 159, 167], 1.0, "#999fa7"),
            ("border", [97, 109, 125], 1.0, "#616d7d"),
            ("borderStrong", [111, 123, 141], 1.0, "#6f7b8d"),
            ("focus", [147, 192, 255], 1.0, "#93c0ff"),
            ("success", [125, 192, 146], 1.0, "#7dc092"),
            ("warning", [205, 168, 92], 1.0, "#cda85c"),
            ("error", [243, 140, 139], 1.0, "#f38c8b"),
            ("info", [142, 177, 221], 1.0, "#8eb1dd"),
            ("scrim", [0, 0, 0], 0.55, "#000000"),
        ]
    }

    fn golden_gray() -> [(&'static str, [u8; 3], f32, &'static str); 23] {
        [
            ("background", [13, 13, 13], 1.0, "#0d0d0d"),
            ("surface", [21, 21, 21], 1.0, "#151515"),
            ("surfaceVariant", [27, 27, 27], 1.0, "#1b1b1b"),
            ("surfaceElevated", [33, 33, 33], 1.0, "#212121"),
            ("surfaceHover", [31, 31, 31], 1.0, "#1f1f1f"),
            ("surfaceActive", [38, 38, 38], 1.0, "#262626"),
            ("primary", [169, 169, 169], 1.0, "#a9a9a9"),
            ("onPrimary", [12, 12, 12], 1.0, "#0c0c0c"),
            ("secondary", [182, 182, 182], 1.0, "#b6b6b6"),
            ("tertiary", [178, 178, 178], 1.0, "#b2b2b2"),
            ("accent", [186, 186, 186], 1.0, "#bababa"),
            ("onAccent", [12, 12, 12], 1.0, "#0c0c0c"),
            ("text", [240, 240, 240], 1.0, "#f0f0f0"),
            ("textSecondary", [194, 194, 194], 1.0, "#c2c2c2"),
            ("textMuted", [158, 158, 158], 1.0, "#9e9e9e"),
            ("border", [108, 108, 108], 1.0, "#6c6c6c"),
            ("borderStrong", [122, 122, 122], 1.0, "#7a7a7a"),
            ("focus", [190, 190, 190], 1.0, "#bebebe"),
            ("success", [136, 190, 143], 1.0, "#88be8f"),
            ("warning", [208, 166, 101], 1.0, "#d0a665"),
            ("error", [238, 145, 134], 1.0, "#ee9186"),
            ("info", [145, 177, 218], 1.0, "#91b1da"),
            ("scrim", [0, 0, 0], 0.55, "#000000"),
        ]
    }

    fn golden_blue() -> [(&'static str, [u8; 3], f32, &'static str); 23] {
        [
            ("background", [11, 13, 17], 1.0, "#0b0d11"),
            ("surface", [18, 21, 26], 1.0, "#12151a"),
            ("surfaceVariant", [24, 27, 34], 1.0, "#181b22"),
            ("surfaceElevated", [30, 33, 40], 1.0, "#1e2128"),
            ("surfaceHover", [27, 31, 39], 1.0, "#1b1f27"),
            ("surfaceActive", [34, 38, 47], 1.0, "#22262f"),
            ("primary", [127, 166, 255], 1.0, "#7fa6ff"),
            ("onPrimary", [9, 12, 19], 1.0, "#090c13"),
            ("secondary", [208, 179, 96], 1.0, "#d0b360"),
            ("tertiary", [234, 158, 115], 1.0, "#ea9e73"),
            ("accent", [0, 217, 181], 1.0, "#00d9b5"),
            ("onAccent", [5, 14, 12], 1.0, "#050e0c"),
            ("text", [238, 240, 244], 1.0, "#eef0f4"),
            ("textSecondary", [191, 194, 202], 1.0, "#bfc2ca"),
            ("textMuted", [154, 158, 167], 1.0, "#9a9ea7"),
            ("border", [99, 108, 126], 1.0, "#636c7e"),
            ("borderStrong", [113, 122, 143], 1.0, "#717a8f"),
            ("focus", [158, 189, 255], 1.0, "#9ebdff"),
            ("success", [125, 192, 146], 1.0, "#7dc092"),
            ("warning", [215, 163, 96], 1.0, "#d7a360"),
            ("error", [243, 140, 139], 1.0, "#f38c8b"),
            ("info", [143, 176, 222], 1.0, "#8fb0de"),
            ("scrim", [0, 0, 0], 0.55, "#000000"),
        ]
    }

    fn golden_quad() -> [(&'static str, [u8; 3], f32, &'static str); 23] {
        [
            ("background", [14, 13, 10], 1.0, "#0e0d0a"),
            ("surface", [23, 21, 16], 1.0, "#171510"),
            ("surfaceVariant", [29, 27, 21], 1.0, "#1d1b15"),
            ("surfaceElevated", [36, 33, 26], 1.0, "#24211a"),
            ("surfaceHover", [34, 31, 24], 1.0, "#221f18"),
            ("surfaceActive", [41, 38, 30], 1.0, "#29261e"),
            ("primary", [254, 125, 109], 1.0, "#fe7d6d"),
            ("onPrimary", [18, 10, 8], 1.0, "#120a08"),
            ("secondary", [204, 181, 101], 1.0, "#ccb565"),
            ("tertiary", [122, 200, 136], 1.0, "#7ac888"),
            ("accent", [152, 186, 255], 1.0, "#98baff"),
            ("onAccent", [9, 12, 19], 1.0, "#090c13"),
            ("text", [242, 240, 236], 1.0, "#f2f0ec"),
            ("textSecondary", [197, 194, 187], 1.0, "#c5c2bb"),
            ("textMuted", [162, 158, 149], 1.0, "#a29e95"),
            ("border", [115, 107, 88], 1.0, "#736b58"),
            ("borderStrong", [129, 122, 103], 1.0, "#817a67"),
            ("focus", [255, 161, 147], 1.0, "#ffa193"),
            ("success", [139, 190, 133], 1.0, "#8bbe85"),
            ("warning", [209, 166, 93], 1.0, "#d1a65d"),
            ("error", [242, 143, 122], 1.0, "#f28f7a"),
            ("info", [137, 178, 220], 1.0, "#89b2dc"),
            ("scrim", [0, 0, 0], 0.55, "#000000"),
        ]
    }

    fn golden_alpha() -> [(&'static str, [u8; 3], f32, &'static str); 23] {
        [
            ("background", [16, 12, 14], 1.0, "#100c0e"),
            ("surface", [24, 19, 22], 1.0, "#181316"),
            ("surfaceVariant", [31, 25, 29], 1.0, "#1f191d"),
            ("surfaceElevated", [38, 31, 35], 1.0, "#261f23"),
            ("surfaceHover", [36, 29, 34], 1.0, "#241d22"),
            ("surfaceActive", [43, 35, 41], 1.0, "#2b2329"),
            ("primary", [239, 124, 191], 1.0, "#ef7cbf"),
            ("onPrimary", [17, 9, 14], 1.0, "#11090e"),
            ("secondary", [108, 201, 188], 1.0, "#6cc9bc"),
            ("tertiary", [155, 193, 119], 1.0, "#9bc177"),
            ("accent", [140, 189, 255], 1.0, "#8cbdff"),
            ("onAccent", [8, 13, 19], 1.0, "#080d13"),
            ("text", [243, 239, 241], 1.0, "#f3eff1"),
            ("textSecondary", [200, 192, 197], 1.0, "#c8c0c5"),
            ("textMuted", [165, 155, 161], 1.0, "#a59ba1"),
            ("border", [122, 103, 115], 1.0, "#7a6773"),
            ("borderStrong", [135, 116, 128], 1.0, "#877480"),
            ("focus", [249, 155, 208], 1.0, "#f99bd0"),
            ("success", [139, 190, 133], 1.0, "#8bbe85"),
            ("warning", [215, 163, 96], 1.0, "#d7a360"),
            ("error", [243, 140, 139], 1.0, "#f38c8b"),
            ("info", [147, 175, 222], 1.0, "#93afde"),
            ("scrim", [0, 0, 0], 0.55, "#000000"),
        ]
    }

    fn assert_golden(palette: &ThemePalette, golden: &[(&str, [u8; 3], f32, &str)], label: &str) {
        assert_eq!(palette.tokens.len(), golden.len(), "{label}: token count");
        for &(key, rgb, alpha, hex) in golden {
            let token = palette
                .token(key)
                .unwrap_or_else(|| panic!("{label}: missing token {key}"));
            assert_eq!(token.rgb, rgb, "{label}: rgb mismatch for {key}");
            assert_eq!(token.hex, hex, "{label}: hex mismatch for {key}");
            assert!(
                (token.alpha - alpha).abs() < 1e-6,
                "{label}: alpha mismatch for {key}: {} vs {alpha}",
                token.alpha
            );
        }
    }

    // --- API / defaults ---------------------------------------------------

    #[test]
    fn versions_defaults_and_token_keys() {
        assert_eq!(ALGORITHM_VERSION, 1);
        assert_eq!(SCHEMA_VERSION, 1);
        let defaults = MonetOptions::default();
        assert_eq!(defaults.strength, 0.6);
        assert_eq!(defaults.representatives, 8);
        assert_eq!(defaults.sample_size, 384);
        assert_eq!(
            defaults,
            MonetOptions {
                strength: 0.6,
                representatives: 8,
                sample_size: 384
            }
        );

        assert_eq!(TOKEN_KEYS.len(), 23);
        let mut unique: Vec<&str> = TOKEN_KEYS.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 23);
        for key in TOKEN_KEYS {
            assert!(!key.is_empty());
        }
    }

    #[test]
    fn api_types_implement_serde() {
        fn assert_serde<T: serde::Serialize + serde::de::DeserializeOwned>() {}
        assert_serde::<ThemeToken>();
        assert_serde::<ThemePalette>();
        assert_serde::<ThemeRepresentative>();
    }

    // --- Color math -------------------------------------------------------

    #[test]
    fn color_math_matches_reference_values() {
        // hex formatting
        assert_eq!(hex_rgb([255, 10, 0]), "#ff0a00");
        assert_eq!(hex_rgb([0, 0, 0]), "#000000");
        assert_eq!(hex_rgb([1, 2, 3]), "#010203");

        // WCAG contrast extremes
        assert!((contrast_ratio([255, 255, 255], [0, 0, 0]) - 21.0).abs() < 1e-9);
        assert!((contrast_ratio([255, 255, 255], [255, 255, 255]) - 1.0).abs() < 1e-9);
        assert!((relative_luminance([255, 255, 255]) - 1.0).abs() < 1e-9);
        assert!(relative_luminance([0, 0, 0]).abs() < 1e-9);

        // OKLCH endpoints. OKLab's matrices leave a ~4e-8 residual chroma on
        // pure white; the reference only zeroes hue when chroma <= 1e-8.
        let white = rgb8_to_oklch([255, 255, 255]);
        assert!((white.lightness - 0.9999999934735462).abs() < 1e-9);
        assert!((white.chroma - 3.727399553519285e-8).abs() < 1e-12);
        assert!((white.hue - 89.87556309590244).abs() < 1e-6);
        let black = rgb8_to_oklch([0, 0, 0]);
        assert!(black.lightness.abs() < 1e-9);
        assert!(black.chroma < 1e-6);
        assert_eq!(black.hue, 0.0);

        // Known perceptual anchors (OKLab matrices).
        let red = rgb8_to_oklch([255, 0, 0]);
        assert!(
            (red.lightness - 0.6279553606).abs() < 1e-6,
            "red L {}",
            red.lightness
        );
        assert!(
            (red.chroma - 0.2576833077).abs() < 1e-6,
            "red C {}",
            red.chroma
        );
        assert!((red.hue - 29.2338851923).abs() < 1e-4, "red H {}", red.hue);
        let blue = rgb8_to_oklch([0, 0, 255]);
        assert!((blue.lightness - 0.4520137184).abs() < 1e-6);
        assert!(
            (blue.hue - 264.0520206381).abs() < 1e-4,
            "blue H {}",
            blue.hue
        );
        let gray128 = rgb8_to_oklch([128, 128, 128]);
        assert!((gray128.lightness - 0.5998708017071177).abs() < 1e-9);
        assert!(gray128.chroma < 1e-6);

        // oklch_to_rgb8 gamut mapping keeps hue and stays in range.
        let mapped = oklch_to_rgb8(0.7, 0.4, 140.0);
        let back = rgb8_to_oklch(mapped);
        assert!(
            (hue_delta(140.0, back.hue)).abs() < 6.0,
            "hue {} vs 140",
            back.hue
        );
        assert!((back.lightness - 0.7).abs() < 0.02);
        // Already-in-gamut colors round-trip.
        assert_eq!(oklch_to_rgb8(0.5, 0.0, 0.0), [99, 99, 99]);
        for rgb in [
            [10, 120, 240],
            [250, 200, 20],
            [40, 170, 80],
            [220, 50, 40],
            [128, 128, 128],
            [200, 100, 50],
        ] {
            let lch = rgb8_to_oklch(rgb);
            assert_eq!(
                oklch_to_rgb8(lch.lightness, lch.chroma, lch.hue),
                rgb,
                "roundtrip {rgb:?}"
            );
        }
        // Out-of-range inputs clamp without panicking.
        let _ = oklch_to_rgb8(5.0, 10.0, 999.0);
        let _ = oklch_to_rgb8(-1.0, -3.0, -40.0);
        let _ = oklch_to_rgb8(f64::NAN, f64::NAN, f64::NAN);
    }

    #[test]
    fn hue_helpers_match_reference() {
        assert!((hue_delta(350.0, 10.0) - 20.0).abs() < 1e-9);
        assert!((hue_delta(10.0, 350.0) + 20.0).abs() < 1e-9);
        assert!((hue_delta(0.0, 180.0) + 180.0).abs() < 1e-9);
        assert!((hue_delta(180.0, 0.0) + 180.0).abs() < 1e-9);
        assert!((hue_delta(359.0, 1.0) - 2.0).abs() < 1e-9);
        assert!((hue_delta(1.0, 359.0) + 2.0).abs() < 1e-9);
        for from in [0.0, 17.5, 123.0, 359.9] {
            for to in [0.0, 45.0, 180.0, 270.0, 359.5] {
                let d = hue_delta(from, to);
                assert!((-180.0..180.0).contains(&d));
            }
        }

        assert_eq!(circular_hue_mean(&[]), (0.0, 0.0));
        let (hue, len) = circular_hue_mean(&[(0.0, 1.0), (90.0, 1.0)]);
        assert!((hue - 45.0).abs() < 1e-9);
        assert!((len - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-9);
        // Opposite hues cancel out.
        assert_eq!(circular_hue_mean(&[(0.0, 1.0), (180.0, 1.0)]), (0.0, 0.0));
        // Weighted mean skews toward the heavier sample.
        let (hue, _) = circular_hue_mean(&[(0.0, 3.0), (90.0, 1.0)]);
        assert!(hue > 0.0 && hue < 20.0);
        // Wrap-around: 350 and 10 average to 0.
        let (hue, len) = circular_hue_mean(&[(350.0, 1.0), (10.0, 1.0)]);
        assert!(hue < 1e-9 || hue > 359.999, "hue {hue}");
        assert!((len - 10.0f64.to_radians().cos()).abs() < 1e-9);

        // mix_lch interpolates along the short arc.
        let a = Lch {
            lightness: 0.2,
            chroma: 0.1,
            hue: 350.0,
        };
        let b = Lch {
            lightness: 0.8,
            chroma: 0.2,
            hue: 10.0,
        };
        let mid = mix_lch(a, b, 0.5);
        assert!((mid.lightness - 0.5).abs() < 1e-12);
        assert!((mid.chroma - 0.15).abs() < 1e-12);
        assert!(mid.hue < 1e-9 || mid.hue > 359.999, "mid hue {}", mid.hue);
        assert_eq!(mix_lch(a, b, -1.0), a);
        assert_eq!(mix_lch(a, b, 2.0), b);
    }

    #[test]
    fn python_rounding_is_banker() {
        assert_eq!(py_round(0.5), 0.0);
        assert_eq!(py_round(1.5), 2.0);
        assert_eq!(py_round(2.5), 2.0);
        assert_eq!(py_round(3.5), 4.0);
        assert_eq!(py_round(-2.5), -2.0);
        assert_eq!(round_digits(0.55, 4), 0.55);
        assert_eq!(round_digits(0.123456, 6), 0.123456);
    }

    // --- Extraction behaviour --------------------------------------------

    #[test]
    fn golden_one_pixel_matches_python_reference() {
        let palette = extract_theme_default(&one_pixel_image()).expect("palette");
        assert_golden(&palette, &golden_one(), "one");
        assert_palette_invariants(&palette, "one");
        assert_eq!(palette.representatives.len(), 1);
        assert_eq!(palette.representatives[0].rgb, [47, 123, 220]);
        assert_eq!(palette.representatives[0].source_rgb, [10, 120, 240]);
        assert!((palette.representatives[0].share - 1.0).abs() < 1e-6);
        assert_eq!(palette.sampled_pixels, 1);
        assert!((palette.coverage - 1.0).abs() < 1e-6);
        assert!((palette.ambient_hue - 256.538).abs() < 1e-3);
        assert!((palette.ambient_strength - 1.0).abs() < 1e-4);
        assert!((palette.primary_contrast - 6.457).abs() < 1e-3);
        assert!((palette.accent_contrast - 8.397).abs() < 1e-3);
        assert!((palette.text_contrast - 13.324).abs() < 1e-3);
        assert!((palette.secondary_text_contrast - 8.577).abs() < 1e-3);
        assert!((palette.border_contrast - 3.07).abs() < 1e-3);
    }

    #[test]
    fn neutral_gray_image_stays_neutral_and_accessible() {
        let palette = extract_theme_default(&gray_image()).expect("palette");
        assert_golden(&palette, &golden_gray(), "gray");
        assert_palette_invariants(&palette, "gray");

        assert_eq!(palette.representatives.len(), 1);
        assert_eq!(palette.representatives[0].rgb, [127, 127, 127]);
        assert_eq!(palette.representatives[0].source_rgb, [128, 128, 128]);
        assert!(palette.ambient_strength < 0.01);
        assert_eq!(palette.ambient_hue, 0.0);

        // Every non-status role is a pure neutral gray (no invented tint).
        for key in [
            "background",
            "surface",
            "surfaceVariant",
            "surfaceElevated",
            "surfaceHover",
            "surfaceActive",
            "primary",
            "onPrimary",
            "secondary",
            "tertiary",
            "accent",
            "onAccent",
            "text",
            "textSecondary",
            "textMuted",
            "border",
            "borderStrong",
            "focus",
        ] {
            let rgb = token_rgb(&palette, key);
            assert!(
                rgb[0] == rgb[1] && rgb[1] == rgb[2],
                "{key} should be gray: {rgb:?}"
            );
            let lch = rgb8_to_oklch(rgb);
            assert!(
                lch.chroma < 0.005,
                "{key} chroma {} should be near zero",
                lch.chroma
            );
        }
        // Status colors keep their identity even on neutral scenes.
        for key in ["success", "warning", "error", "info"] {
            assert!(
                rgb8_to_oklch(token_rgb(&palette, key)).chroma > 0.03,
                "{key} stays chromatic"
            );
        }
    }

    #[test]
    fn vivid_blue_image_yields_bluish_primary() {
        let palette = extract_theme_default(&blue_image()).expect("palette");
        assert_golden(&palette, &golden_blue(), "blue");
        assert_palette_invariants(&palette, "blue");

        let primary = rgb8_to_oklch(token_rgb(&palette, "primary"));
        assert!(
            primary.hue > 230.0 && primary.hue < 300.0,
            "primary should be bluish, hue {}",
            primary.hue
        );
        assert!(primary.chroma > 0.06, "primary should be chromatic");
        let primary_rgb = token_rgb(&palette, "primary");
        assert!(
            primary_rgb[2] > primary_rgb[0],
            "primary blue channel dominates"
        );

        // Ambient hue tracks the dominant blue.
        assert!(palette.ambient_hue > 240.0 && palette.ambient_hue < 290.0);
        assert!(palette.ambient_strength > 0.9);
        assert_eq!(palette.representatives.len(), 2);
        assert!((palette.representatives[0].share - 0.984375).abs() < 1e-6);
        assert_eq!(palette.representatives[0].rgb, [40, 83, 211]);
        assert_eq!(palette.representatives[1].rgb, [219, 182, 75]);
        assert!((palette.primary_contrast - 6.348).abs() < 1e-3);
        assert!((palette.border_contrast - 3.051).abs() < 1e-3);
    }

    #[test]
    fn quadrants_match_python_reference() {
        let palette = extract_theme_default(&quad_image()).expect("palette");
        assert_golden(&palette, &golden_quad(), "quad");
        assert_palette_invariants(&palette, "quad");
        let reps: Vec<([u8; 3], [u8; 3], f32)> = palette
            .representatives
            .iter()
            .map(|r| (r.rgb, r.source_rgb, r.share))
            .collect();
        assert_eq!(
            reps,
            vec![
                ([56, 100, 205], [40, 90, 220], 0.25),
                ([62, 161, 87], [40, 170, 80], 0.25),
                ([205, 72, 60], [220, 50, 40], 0.25),
                ([212, 182, 79], [240, 200, 40], 0.25),
            ]
        );
        assert!((palette.ambient_hue - 88.675).abs() < 1e-2);
        assert!((palette.ambient_strength - 0.1864).abs() < 1e-3);
    }

    #[test]
    fn alpha_weights_and_cutoff_match_python_reference() {
        let palette = extract_theme_default(&alpha_image()).expect("palette");
        assert_golden(&palette, &golden_alpha(), "alpha");
        assert_palette_invariants(&palette, "alpha");
        // Opaque region (256 px) vs 50% region (256 px at alpha 128):
        // share = 256 / (256 + 128.5) = 0.665796...
        assert_eq!(palette.sampled_pixels, 512);
        assert_eq!(palette.representatives.len(), 2);
        assert_eq!(palette.representatives[0].rgb, [203, 65, 153]);
        assert_eq!(palette.representatives[0].source_rgb, [220, 30, 160]);
        assert!((palette.representatives[0].share - 0.665796).abs() < 1e-5);
        assert_eq!(palette.representatives[1].rgb, [74, 198, 182]);
        assert_eq!(palette.representatives[1].source_rgb, [10, 220, 200]);
        assert!((palette.representatives[1].share - 0.334204).abs() < 1e-5);
    }

    #[test]
    fn alpha_weighting_orders_shares_by_alpha() {
        // Equal area; left alpha 255, right alpha 64 -> shares 255/(255+64).
        let image = rgba_image(32, 8, |x, _| {
            if x < 16 {
                [100, 200, 50, 255]
            } else {
                [50, 100, 200, 64]
            }
        });
        let palette = extract_theme_default(&image).expect("palette");
        assert_palette_invariants(&palette, "alpha-weight");
        assert_eq!(palette.representatives.len(), 2);
        let first = &palette.representatives[0];
        let second = &palette.representatives[1];
        assert_eq!(first.source_rgb, [100, 200, 50]);
        assert_eq!(second.source_rgb, [50, 100, 200]);
        let expected_first = 255.0 / (255.0 + 64.0);
        assert!(
            (first.share - expected_first).abs() < 1e-4,
            "share {}",
            first.share
        );
        assert!((second.share - (1.0 - expected_first)).abs() < 1e-4);
        assert_eq!(palette.sampled_pixels, 256);
    }

    #[test]
    fn fully_transparent_returns_none() {
        let image = solid(16, 16, [10, 100, 200, 0]);
        assert!(extract_theme_default(&image).is_none());
        let palette = extract_theme(&image, &MonetOptions::default());
        assert!(palette.is_none());

        // Alpha 7 is below the cutoff everywhere -> None.
        let below = rgba_image(16, 16, |x, y| {
            [
                x as u8 * 16,
                y as u8 * 16,
                200,
                if (x + y) % 2 == 0 { 0 } else { 7 },
            ]
        });
        assert!(extract_theme_default(&below).is_none());

        // Alpha 8 is the smallest visible value -> Some.
        let visible = solid(16, 16, [10, 100, 200, 8]);
        let palette = extract_theme_default(&visible).expect("alpha 8 is visible");
        assert_eq!(palette.sampled_pixels, 256);
        assert_palette_invariants(&palette, "alpha8");
    }

    #[test]
    fn one_by_one_works_for_various_colors() {
        for rgba in [
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [12, 34, 56, 8],
        ] {
            let palette = extract_theme_default(&solid(1, 1, rgba))
                .unwrap_or_else(|| panic!("1x1 {rgba:?} should produce a palette"));
            assert_palette_invariants(&palette, &format!("1x1-{rgba:?}"));
            assert_eq!(palette.representatives.len(), 1);
            assert_eq!(palette.sampled_pixels, 1);
        }
        // 1x1 transparent -> None.
        assert!(extract_theme_default(&solid(1, 1, [255, 255, 255, 0])).is_none());
    }

    #[test]
    fn same_input_twice_is_identical() {
        let images = [
            blue_image(),
            quad_image(),
            alpha_image(),
            gray_image(),
            rgba_image(96, 64, |x, y| {
                [
                    (x.wrapping_mul(37).wrapping_add(y * 11)) as u8,
                    (y.wrapping_mul(53).wrapping_add(x * 7)) as u8,
                    ((x ^ y).wrapping_mul(29)) as u8,
                    if (x + y) % 17 == 0 { 0 } else { 255 },
                ]
            }),
        ];
        for image in &images {
            let a = extract_theme_default(image).expect("palette");
            let b = extract_theme_default(image).expect("palette");
            assert_eq!(a, b, "same input must produce identical palettes");
        }
        // Different options are deterministic too.
        let opts = MonetOptions {
            strength: 1.0,
            representatives: 12,
            sample_size: 64,
        };
        let a = extract_theme(&quad_image(), &opts).expect("palette");
        let b = extract_theme(&quad_image(), &opts).expect("palette");
        assert_eq!(a, b);
    }

    #[test]
    fn options_are_clamped() {
        let image = quad_image();
        let run = |opts: MonetOptions| extract_theme(&image, &opts).expect("palette");

        assert_eq!(
            run(MonetOptions {
                strength: -2.0,
                representatives: 8,
                sample_size: 384
            }),
            run(MonetOptions {
                strength: 0.0,
                representatives: 8,
                sample_size: 384
            })
        );
        assert_eq!(
            run(MonetOptions {
                strength: 3.0,
                representatives: 8,
                sample_size: 384
            }),
            run(MonetOptions {
                strength: 1.0,
                representatives: 8,
                sample_size: 384
            })
        );
        assert_eq!(
            run(MonetOptions {
                strength: 0.6,
                representatives: 0,
                sample_size: 384
            }),
            run(MonetOptions {
                strength: 0.6,
                representatives: 1,
                sample_size: 384
            })
        );
        assert_eq!(
            run(MonetOptions {
                strength: 0.6,
                representatives: 99,
                sample_size: 384
            }),
            run(MonetOptions {
                strength: 0.6,
                representatives: 12,
                sample_size: 384
            })
        );
        assert_eq!(
            run(MonetOptions {
                strength: 0.6,
                representatives: 8,
                sample_size: 1
            }),
            run(MonetOptions {
                strength: 0.6,
                representatives: 8,
                sample_size: 64
            })
        );
        assert_eq!(
            run(MonetOptions {
                strength: 0.6,
                representatives: 8,
                sample_size: 100_000
            }),
            run(MonetOptions {
                strength: 0.6,
                representatives: 8,
                sample_size: 1024
            })
        );
        // A NaN strength falls back to the default rather than poisoning math.
        let nan = run(MonetOptions {
            strength: f32::NAN,
            representatives: 8,
            sample_size: 384,
        });
        assert_eq!(nan, run(MonetOptions::default()));
        assert_palette_invariants(&nan, "nan-strength");
    }

    #[test]
    fn strength_zero_and_one_are_both_valid() {
        let image = blue_image();
        let zero = extract_theme(
            &image,
            &MonetOptions {
                strength: 0.0,
                ..MonetOptions::default()
            },
        )
        .expect("palette");
        let mid = extract_theme_default(&image).expect("palette");
        let full = extract_theme(
            &image,
            &MonetOptions {
                strength: 1.0,
                ..MonetOptions::default()
            },
        )
        .expect("palette");
        for (label, palette) in [("zero", &zero), ("mid", &mid), ("full", &full)] {
            assert_palette_invariants(palette, label);
            let primary = rgb8_to_oklch(token_rgb(palette, "primary"));
            assert!(
                primary.hue > 230.0 && primary.hue < 300.0,
                "{label}: primary hue {}",
                primary.hue
            );
        }
        assert_ne!(zero.tokens, full.tokens);
        assert_ne!(zero.tokens, mid.tokens);
    }

    // --- Palette guarantees across synthetic inputs ----------------------

    fn synthetic_patterns() -> Vec<(&'static str, RgbaImage)> {
        let mut patterns: Vec<(&'static str, RgbaImage)> = vec![
            ("white", solid(24, 24, [255, 255, 255, 255])),
            ("black", solid(24, 24, [0, 0, 0, 255])),
            ("mid-gray", solid(24, 24, [96, 96, 96, 255])),
            ("red", solid(16, 16, [255, 0, 0, 255])),
            ("green", solid(16, 16, [0, 255, 0, 255])),
            ("blue", solid(16, 16, [0, 0, 255, 255])),
            ("cyan", solid(16, 16, [0, 255, 255, 255])),
            ("magenta", solid(16, 16, [255, 0, 255, 255])),
            ("yellow", solid(16, 16, [255, 255, 0, 255])),
            ("tinted-low-chroma", solid(24, 24, [90, 100, 120, 255])),
            ("quad", quad_image()),
            ("blue", blue_image()),
            ("alpha", alpha_image()),
        ];
        patterns.push((
            "gray-gradient",
            rgba_image(64, 16, |x, _| {
                let v = (x as f64 * 255.0 / 63.0).round_ties_even() as u8;
                [v, v, v, 255]
            }),
        ));
        let wheel: [[u8; 3]; 12] = [
            [230, 60, 50],
            [235, 130, 40],
            [235, 205, 50],
            [150, 220, 60],
            [60, 200, 90],
            [40, 190, 160],
            [40, 150, 225],
            [60, 90, 220],
            [120, 70, 210],
            [190, 60, 200],
            [225, 60, 140],
            [150, 90, 60],
        ];
        patterns.push((
            "hue-wheel",
            rgba_image(96, 24, |x, y| {
                let stripe = ((x * 12) / 96) as usize;
                let idx = (stripe + if y >= 12 { 3 } else { 0 }) % 12;
                let c = wheel[idx];
                [c[0], c[1], c[2], 255]
            }),
        ));
        patterns.push((
            "checker-complementary",
            rgba_image(48, 48, |x, y| {
                if ((x / 4) + (y / 4)) % 2 == 0 {
                    [230, 40, 30, 255]
                } else {
                    [20, 160, 230, 255]
                }
            }),
        ));
        patterns.push((
            "alpha-gradient",
            rgba_image(48, 24, |x, y| {
                let a = ((x * 255) / 47) as u8;
                let c = if y < 12 {
                    [240, 140, 30]
                } else {
                    [40, 120, 230]
                };
                [c[0], c[1], c[2], a]
            }),
        ));
        patterns.push((
            "low-chroma-with-vivid",
            rgba_image(32, 32, |x, _| {
                if x < 16 {
                    [120, 128, 140, 255]
                } else {
                    [230, 60, 50, 255]
                }
            }),
        ));
        patterns.push((
            "near-complementary",
            rgba_image(32, 32, |x, _| {
                if x < 16 {
                    [140, 30, 220, 255]
                } else {
                    [200, 220, 20, 255]
                }
            }),
        ));
        patterns.push((
            "tinted-muted",
            rgba_image(32, 32, |x, y| {
                if (x / 8 + y / 8) % 2 == 0 {
                    [120, 128, 140, 255]
                } else {
                    [128, 120, 132, 255]
                }
            }),
        ));
        patterns.push((
            "all-hues-saturated",
            rgba_image(48, 48, |x, y| {
                let hue_index = ((x * 16) / 48) as usize % 16;
                let base = match hue_index {
                    0 => [255, 0, 0],
                    1 => [255, 128, 0],
                    2 => [255, 255, 0],
                    3 => [128, 255, 0],
                    4 => [0, 255, 0],
                    5 => [0, 255, 128],
                    6 => [0, 255, 255],
                    7 => [0, 128, 255],
                    8 => [0, 0, 255],
                    9 => [128, 0, 255],
                    10 => [255, 0, 255],
                    11 => [255, 0, 128],
                    12 => [180, 60, 60],
                    13 => [60, 180, 60],
                    14 => [60, 60, 180],
                    _ => [180, 180, 60],
                };
                let shade = if y < 24 { 1.0 } else { 0.60 };
                [
                    (base[0] as f64 * shade) as u8,
                    (base[1] as f64 * shade) as u8,
                    (base[2] as f64 * shade) as u8,
                    255,
                ]
            }),
        ));
        // Deterministic pseudo-random noise including transparent pixels.
        let mut state: u32 = 0x1234_5678;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        let mut noise = Vec::with_capacity(64 * 64 * 4);
        for _ in 0..64 * 64 {
            let r = next();
            let g = next();
            let b = next();
            let a = next();
            noise.extend_from_slice(&[r, g, b, a]);
        }
        patterns.push((
            "noise",
            RgbaImage::from_rgba(64, 64, noise).expect("valid noise image"),
        ));
        patterns
    }

    #[test]
    fn all_synthetic_patterns_satisfy_palette_guarantees() {
        for (name, image) in synthetic_patterns() {
            let palette = extract_theme_default(&image)
                .unwrap_or_else(|| panic!("{name}: expected a palette"));
            assert_palette_invariants(&palette, name);
        }
    }

    #[test]
    fn all_synthetic_patterns_satisfy_guarantees_across_options() {
        let options = [
            MonetOptions {
                strength: 0.0,
                representatives: 1,
                sample_size: 64,
            },
            MonetOptions {
                strength: 1.0,
                representatives: 3,
                sample_size: 64,
            },
            MonetOptions {
                strength: 0.3,
                representatives: 12,
                sample_size: 128,
            },
            MonetOptions {
                strength: 0.6,
                representatives: 8,
                sample_size: 1024,
            },
        ];
        for (name, image) in synthetic_patterns() {
            // A few patterns are built with 64px sides; forcing sample_size 64
            // still downsamples some of them, exercising that path too.
            for (index, opts) in options.iter().enumerate() {
                let palette = extract_theme(&image, opts)
                    .unwrap_or_else(|| panic!("{name}#{index}: expected a palette"));
                assert_palette_invariants(&palette, &format!("{name}#{index}"));
                assert!(
                    palette.representatives.len() <= opts.representatives,
                    "{name}#{index}: representative cap"
                );
            }
        }
    }

    // --- Downsampling / resampling ---------------------------------------

    #[test]
    fn target_dimensions_follow_reference_formula() {
        assert_eq!(target_dimensions(1920, 1080, 384), (384, 216));
        assert_eq!(target_dimensions(64, 64, 384), (64, 64));
        assert_eq!(target_dimensions(384, 384, 384), (384, 384));
        assert_eq!(target_dimensions(385, 100, 384), (384, 100));
        assert_eq!(target_dimensions(65, 10, 64), (64, 10));
        assert_eq!(target_dimensions(100, 100, 64), (64, 64));
        assert_eq!(target_dimensions(1920, 1, 384), (384, 1));
        assert_eq!(target_dimensions(1, 1920, 384), (1, 384));
        assert_eq!(target_dimensions(1000, 3, 64), (64, 1));
        assert_eq!(target_dimensions(4096, 4096, 64), (64, 64));
    }

    #[test]
    fn resample_preserves_uniform_opaque_and_semi_transparent_colors() {
        let (pixels, w, h) = downsample_rgba(&solid(128, 64, [200, 100, 50, 255]), 64);
        assert_eq!((w, h), (64, 32));
        assert_eq!(pixels.len(), 64 * 32);
        assert!(pixels.iter().all(|&p| p == [200, 100, 50, 255]));

        let (pixels, w, h) = downsample_rgba(&solid(128, 64, [200, 100, 50, 128]), 64);
        assert_eq!((w, h), (64, 32));
        // Matches Pillow's premultiply-truncate / un-premultiply-round path.
        assert!(pixels.iter().all(|&p| p == [199, 100, 50, 128]));

        let (pixels, _, _) = downsample_rgba(&solid(128, 64, [200, 100, 50, 16]), 64);
        assert!(pixels.iter().all(|&p| p == [191, 96, 48, 16]));

        // Alpha below the cutoff is cleared entirely.
        let (pixels, _, _) = downsample_rgba(&solid(128, 8, [200, 100, 50, 4]), 64);
        assert!(pixels.iter().all(|&p| p == [0, 0, 0, 0]));
    }

    #[test]
    fn resample_hand_computed_small_cases() {
        // 4x1 -> 2x1: equal-weight average of two opaque pixels per target.
        let image = rgba_image(4, 1, |x, _| match x {
            0 => [255, 0, 0, 255],
            1 => [0, 0, 0, 255],
            _ => [0, 0, 255, 255],
        });
        let pixels = resample_area(&image, 2, 1);
        // 255/2 = 127.5 rounds half-to-even -> 128.
        assert_eq!(pixels, vec![[128, 0, 0, 255], [0, 0, 255, 255]]);

        // 1x4 -> 1x2 vertical split.
        let image = rgba_image(1, 4, |_, y| {
            if y < 2 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            }
        });
        let pixels = resample_area(&image, 1, 2);
        assert_eq!(pixels, vec![[255, 0, 0, 255], [0, 0, 255, 255]]);

        // 3x1 -> 2x1: fractional spans [0,1.5) and [1.5,3) with weights 2/3, 1/3.
        let image = rgba_image(3, 1, |x, _| {
            if x == 0 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            }
        });
        let pixels = resample_area(&image, 2, 1);
        assert_eq!(pixels[0], [170, 0, 85, 255]);
        assert_eq!(pixels[1], [0, 0, 255, 255]);
    }

    #[test]
    fn resample_handles_fractional_ratios_uniformly() {
        let cases = [
            (129u32, 97u32, 64u32),
            (65, 10, 64),
            (200, 3, 64),
            (3, 200, 64),
            (127, 131, 100),
            (100, 50, 64),
        ];
        for (w, h, sample) in cases {
            let expected_dims = target_dimensions(w, h, sample);
            let (pixels, tw, th) = downsample_rgba(&solid(w, h, [255, 128, 1, 255]), sample);
            assert_eq!((tw, th), expected_dims, "{w}x{h}@{sample} dims");
            assert_eq!(pixels.len(), (tw * th) as usize);
            assert!(
                pixels.iter().all(|&p| p == [255, 128, 1, 255]),
                "{w}x{h}@{sample}: opaque uniform image must stay exact"
            );

            let (pixels, tw, th) = downsample_rgba(&solid(w, h, [200, 100, 50, 128]), sample);
            assert_eq!((tw, th), expected_dims);
            assert!(
                pixels.iter().all(|&p| p == [199, 100, 50, 128]),
                "{w}x{h}@{sample}: semi-transparent uniform image"
            );
        }
    }

    #[test]
    fn resample_does_not_bleed_transparent_rgb() {
        // Left half fully transparent with bright green RGB; right half blue.
        let image = rgba_image(128, 1, |x, _| {
            if x < 64 {
                [0, 255, 0, 0]
            } else {
                [0, 0, 255, 255]
            }
        });
        let (pixels, w, h) = downsample_rgba(&image, 64);
        assert_eq!((w, h), (64, 1));
        assert!(pixels[..32].iter().all(|&p| p == [0, 0, 0, 0]));
        assert!(pixels[32..].iter().all(|&p| p == [0, 0, 255, 255]));
    }

    #[test]
    fn resample_keeps_crisp_split_on_exact_boundaries() {
        let image = rgba_image(128, 1, |x, _| {
            if x < 64 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            }
        });
        let (pixels, w, h) = downsample_rgba(&image, 64);
        assert_eq!((w, h), (64, 1));
        assert!(pixels[..32].iter().all(|&p| p == [255, 0, 0, 255]));
        assert!(pixels[32..].iter().all(|&p| p == [0, 0, 255, 255]))
    }

    #[test]
    fn solid_images_equal_their_one_pixel_equivalent() {
        for rgba in [
            [40, 80, 200, 255],
            [128, 128, 128, 255],
            [250, 180, 30, 255],
        ] {
            let small = extract_theme_default(&solid(1, 1, rgba)).expect("palette");
            let large = extract_theme_default(&solid(1000, 800, rgba)).expect("palette");
            assert_eq!(
                small.tokens, large.tokens,
                "solid {rgba:?} must not depend on size"
            );
            assert_eq!(small.representatives.len(), large.representatives.len());
            assert_eq!(small.representatives[0].rgb, large.representatives[0].rgb);
            assert_eq!(
                small.representatives[0].source_rgb,
                large.representatives[0].source_rgb
            );
            assert!((large.coverage - 1.0).abs() < 1e-6);
            assert_eq!(large.sampled_pixels, (384 * 307) as usize);
        }
    }

    #[test]
    fn tiny_opaque_island_survives_downsampling() {
        // 4096x1 with a single opaque pixel: the 64-wide downsample would
        // average alpha down to ~4 (< 8). The source has a visible pixel, so
        // extraction must still return a palette.
        let pixel = [12, 200, 99, 255];
        let image = rgba_image(4096, 1, |x, _| if x == 1234 { pixel } else { [0, 0, 0, 0] });
        let down = resample_area(&image, 64, 1);
        assert!(down.iter().all(|&p| p == [0, 0, 0, 0]));

        // With sample_size 64 the opaque pixel averages down to alpha 4 and
        // vanishes from the resampled image; the fallback must inspect the
        // source and still find it.
        let opts = MonetOptions {
            sample_size: 64,
            ..MonetOptions::default()
        };
        let palette = extract_theme(&image, &opts).expect("fallback palette");
        assert_palette_invariants(&palette, "island");
        assert_eq!(palette.representatives.len(), 1);
        assert_eq!(palette.representatives[0].source_rgb, [12, 200, 99]);
        assert_eq!(palette.sampled_pixels, 1);

        // With the default sample_size the pixel survives resampling as a
        // faint premultiplied sample (box filter keeps it proportional).
        let default_palette = extract_theme_default(&image).expect("default palette");
        assert_palette_invariants(&default_palette, "island-default");
        assert_eq!(default_palette.representatives.len(), 1);
        assert!(default_palette.sampled_pixels >= 1);
    }

    #[test]
    fn downsampling_target_is_bounded_by_sample_size() {
        // 700x500 noise-like image > sample_size 128 -> target 128x91.
        let image = rgba_image(700, 500, |x, y| {
            [
                (x * 7 + y * 3) as u8,
                (x * 5 + y * 11) as u8,
                (x ^ y) as u8,
                if (x + y) % 23 == 0 { 0 } else { 255 },
            ]
        });
        let (pixels, w, h) = downsample_rgba(&image, 128);
        assert_eq!((w, h), (128, 91));
        assert_eq!(pixels.len(), 128 * 91);

        let opts = MonetOptions {
            sample_size: 64,
            ..MonetOptions::default()
        };
        let palette = extract_theme(&image, &opts).expect("palette");
        assert_palette_invariants(&palette, "downsampled");
        assert!(palette.representatives.len() <= 8);
    }

    // --- Performance smoke test ------------------------------------------

    #[test]
    fn extracts_1920x1080_within_reasonable_time() {
        let image = rgba_image(1920, 1080, |x, y| {
            let band = (x * 6 / 1920) as u8;
            let shade = (y * 255 / 1079) as u8;
            let r = 20u8
                .wrapping_add(band.wrapping_mul(37))
                .wrapping_add(shade / 4);
            let g = 40u8.wrapping_add(shade / 2);
            let b = 220u8.wrapping_sub(band.wrapping_mul(23));
            let a = if x < 200 && y < 150 { 0 } else { 255 };
            [r, g, b, a]
        });
        let started = std::time::Instant::now();
        let palette = extract_theme_default(&image).expect("palette");
        let elapsed = started.elapsed();
        assert_palette_invariants(&palette, "1080p");
        if !cfg!(debug_assertions) {
            // Release builds should be far below this; debug builds are slow.
            assert!(
                elapsed.as_millis() < 200,
                "1920x1080 extraction took {elapsed:?}"
            );
        }
        println!("1920x1080 extraction took {elapsed:?}");
    }

    #[test]
    fn large_full_hd_plus_image_with_small_sample_size() {
        // 5.76M pixels: exercises the streaming resampler on a large source
        // without allocating anything proportional to the full image.
        let image = rgba_image(3200, 1800, |x, y| {
            [
                (x * 255 / 3199) as u8,
                (y * 255 / 1799) as u8,
                ((x + y) * 255 / 4998) as u8,
                if x < 100 && y < 100 { 0 } else { 255 },
            ]
        });
        let opts = MonetOptions {
            sample_size: 64,
            ..MonetOptions::default()
        };
        let palette = extract_theme(&image, &opts).expect("palette");
        assert_palette_invariants(&palette, "3200x1800");
        // 3200x1800 resamples to 64x36; the 100x100 transparent corner
        // covers target columns 0..2 and rows 0..2, i.e. 4 hidden pixels.
        assert_eq!(palette.sampled_pixels, 64 * 36 - 4);
    }

    #[test]
    fn extreme_aspect_ratios_work() {
        let dims = [
            (32768u32, 1u32),
            (1, 32768),
            (32768, 2),
            (2, 32768),
            (4096, 3),
            (3, 4096),
        ];
        for (w, h) in dims {
            let image = rgba_image(w, h, |x, y| {
                [
                    (x % 256) as u8,
                    (y % 256) as u8,
                    ((x * 13 + y * 7) % 256) as u8,
                    if (x + y) % 5 == 0 { 100 } else { 255 },
                ]
            });
            for sample_size in [64u32, 384, 1024] {
                let opts = MonetOptions {
                    sample_size,
                    ..MonetOptions::default()
                };
                let palette = extract_theme(&image, &opts)
                    .unwrap_or_else(|| panic!("{w}x{h}@{sample_size}: palette"));
                assert_palette_invariants(&palette, &format!("{w}x{h}@{sample_size}"));
            }
        }
    }

    #[test]
    fn coverage_drops_when_candidates_are_truncated() {
        // 4096 pixels spread over far more than MAX_CANDIDATES bins.
        let image = rgba_image(64, 64, |x, y| {
            [
                (x * 4 + y / 16) as u8,
                (y * 4 + x / 16) as u8,
                ((x * 7 + y * 13) % 256) as u8,
                255,
            ]
        });
        let palette = extract_theme_default(&image).expect("palette");
        assert_palette_invariants(&palette, "truncated");
        assert_eq!(palette.sampled_pixels, 4096);
        assert!(
            palette.coverage > 0.0 && palette.coverage < 1.0,
            "coverage should reflect truncation, got {}",
            palette.coverage
        );
        // Still deterministic with truncated candidate sets.
        assert_eq!(palette, extract_theme_default(&image).expect("palette"));
    }

    #[test]
    fn representative_tie_break_sorts_by_rgb() {
        let mk = |rgb: [u8; 3]| Sample {
            rgb,
            lab: rgb8_to_oklab(rgb),
            weight: 1.0,
        };
        let samples = vec![mk([200, 10, 10]), mk([10, 200, 10]), mk([10, 10, 200])];
        let reps = extract_representatives(&samples, 8);
        assert_eq!(reps.len(), 3);
        assert_eq!(reps[0].rgb, [10, 10, 200]);
        assert_eq!(reps[1].rgb, [10, 200, 10]);
        assert_eq!(reps[2].rgb, [200, 10, 10]);
        for rep in &reps {
            assert!((rep.share - 1.0 / 3.0).abs() < 1e-12);
        }
    }

    #[test]
    fn close_medoids_merge_and_keep_better_supported_sample() {
        let mk = |rgb: [u8; 3], weight: f64| Sample {
            rgb,
            lab: rgb8_to_oklab(rgb),
            weight,
        };
        // [10,10,10] and [12,12,12] are well inside MERGE_DISTANCE.
        let samples = vec![mk([10, 10, 10], 1.0), mk([12, 12, 12], 2.0)];
        assert!(
            lab_distance(rgb8_to_oklab([10, 10, 10]), rgb8_to_oklab([12, 12, 12])) < MERGE_DISTANCE
        );
        let reps = extract_representatives(&samples, 8);
        assert_eq!(reps.len(), 1);
        assert_eq!(reps[0].rgb, [12, 12, 12]);
        assert!((reps[0].share - 1.0).abs() < 1e-12);
    }

    #[test]
    fn kmeans_handles_more_clusters_than_samples() {
        let mk = |rgb: [u8; 3]| Sample {
            rgb,
            lab: rgb8_to_oklab(rgb),
            weight: 1.0,
        };
        let samples = vec![mk([255, 0, 0]), mk([0, 255, 0])];
        let clusters = cluster(&samples, 8);
        assert_eq!(clusters.len(), 2);
        assert_eq!(clusters[0], vec![0]);
        assert_eq!(clusters[1], vec![1]);
        // count is clamped to at least 1
        let one = extract_representatives(&samples, 0);
        assert_eq!(one.len(), 1);
        // A zero cluster request is clamped to a single cluster.
        let clusters0 = cluster(&[mk([255, 0, 0]), mk([0, 255, 0])], 0);
        assert_eq!(clusters0, vec![vec![0, 1]]);
    }
}
