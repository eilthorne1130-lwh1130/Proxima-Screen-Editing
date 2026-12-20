//! Resource limits for untrusted images and edit operations.

use serde::{Deserialize, Serialize};

/// Absolute ceiling that configuration may not raise above.
pub const HARD_MAX_IMAGE_PIXELS: u64 = 100_000_000;
/// Absolute ceiling for either image dimension.
pub const HARD_MAX_IMAGE_SIDE: u32 = 32_768;
/// Absolute ceiling for the compressed PNG byte length.
pub const HARD_MAX_PNG_BYTES: usize = 128 * 1024 * 1024;
/// Absolute ceiling for the number of live strokes.
pub const HARD_MAX_STROKES: usize = 65_536;
/// Absolute ceiling for the number of points in one stroke.
pub const HARD_MAX_POINTS_PER_STROKE: usize = 1_000_000;
/// Absolute ceiling for the total number of points across all live strokes.
pub const HARD_MAX_TOTAL_POINTS: usize = 2_000_000;
/// Absolute ceiling for stroke width in image pixels.
pub const HARD_MAX_STROKE_WIDTH: f32 = 1024.0;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Limits {
    /// Maximum decoded pixel count (`width * height`).
    pub max_image_pixels: u64,
    /// Maximum width or height in pixels.
    pub max_image_side: u32,
    /// Maximum compressed PNG byte length.
    pub max_png_bytes: usize,
    /// Maximum number of live strokes.
    pub max_strokes: usize,
    /// Maximum number of points in one stroke.
    pub max_points_per_stroke: usize,
    /// Maximum total number of points across all live strokes.
    pub max_total_points: usize,
    /// Maximum stroke width in image pixels.
    pub max_stroke_width: f32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_image_pixels: 64_000_000,
            max_image_side: 16_384,
            max_png_bytes: HARD_MAX_PNG_BYTES,
            max_strokes: 4096,
            max_points_per_stroke: 50_000,
            max_total_points: 500_000,
            max_stroke_width: 256.0,
        }
    }
}

impl Limits {
    /// The absolute hard ceilings. Every value here is accepted by
    /// [`Limits::clamped`] unchanged.
    pub fn hard() -> Self {
        Self {
            max_image_pixels: HARD_MAX_IMAGE_PIXELS,
            max_image_side: HARD_MAX_IMAGE_SIDE,
            max_png_bytes: HARD_MAX_PNG_BYTES,
            max_strokes: HARD_MAX_STROKES,
            max_points_per_stroke: HARD_MAX_POINTS_PER_STROKE,
            max_total_points: HARD_MAX_TOTAL_POINTS,
            max_stroke_width: HARD_MAX_STROKE_WIDTH,
        }
    }

    /// Clamp configuration-provided limits into the hard safety envelope.
    ///
    /// The result is idempotent: clamping an already clamped value yields the
    /// same value. `max_total_points` is always at least
    /// `max_points_per_stroke`, and invalid/non-finite stroke widths fall back
    /// to the default.
    pub fn clamped(mut self) -> Self {
        let default = Self::default();
        self.max_image_pixels = self.max_image_pixels.clamp(1, HARD_MAX_IMAGE_PIXELS);
        self.max_image_side = self.max_image_side.clamp(1, HARD_MAX_IMAGE_SIDE);
        self.max_png_bytes = self.max_png_bytes.clamp(1, HARD_MAX_PNG_BYTES);
        self.max_strokes = self.max_strokes.clamp(1, HARD_MAX_STROKES);
        self.max_points_per_stroke = self
            .max_points_per_stroke
            .clamp(1, HARD_MAX_POINTS_PER_STROKE);
        // HARD_MAX_TOTAL_POINTS >= HARD_MAX_POINTS_PER_STROKE, so the lower
        // bound never exceeds the upper bound.
        self.max_total_points = self
            .max_total_points
            .clamp(self.max_points_per_stroke, HARD_MAX_TOTAL_POINTS);
        if !self.max_stroke_width.is_finite() || self.max_stroke_width <= 0.0 {
            self.max_stroke_width = default.max_stroke_width;
        } else {
            self.max_stroke_width = self.max_stroke_width.min(HARD_MAX_STROKE_WIDTH);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn defaults_and_hard_caps_are_fixed_points() {
        let default = Limits::default();
        assert_eq!(default.clamped(), default);
        let hard = Limits::hard();
        assert_eq!(hard.clamped(), hard);
        assert!(hard.max_total_points >= hard.max_points_per_stroke);
    }

    #[test]
    fn clamped_caps_absurd_values() {
        let raw = Limits {
            max_image_pixels: u64::MAX,
            max_image_side: u32::MAX,
            max_png_bytes: usize::MAX,
            max_strokes: usize::MAX,
            max_points_per_stroke: usize::MAX,
            max_total_points: usize::MAX,
            max_stroke_width: f32::MAX,
        };
        let c = raw.clamped();
        assert_eq!(c.max_image_pixels, HARD_MAX_IMAGE_PIXELS);
        assert_eq!(c.max_image_side, HARD_MAX_IMAGE_SIDE);
        assert_eq!(c.max_png_bytes, HARD_MAX_PNG_BYTES);
        assert_eq!(c.max_strokes, HARD_MAX_STROKES);
        assert_eq!(c.max_points_per_stroke, HARD_MAX_POINTS_PER_STROKE);
        assert_eq!(c.max_total_points, HARD_MAX_TOTAL_POINTS);
        assert_eq!(c.max_stroke_width, HARD_MAX_STROKE_WIDTH);
        assert_eq!(c.clamped(), c);
    }

    #[test]
    fn clamped_raises_zeroes_to_one() {
        let c = Limits {
            max_image_pixels: 0,
            max_image_side: 0,
            max_png_bytes: 0,
            max_strokes: 0,
            max_points_per_stroke: 0,
            max_total_points: 0,
            max_stroke_width: 0.0,
        }
        .clamped();
        assert_eq!(c.max_image_pixels, 1);
        assert_eq!(c.max_image_side, 1);
        assert_eq!(c.max_png_bytes, 1);
        assert_eq!(c.max_strokes, 1);
        assert_eq!(c.max_points_per_stroke, 1);
        assert_eq!(c.max_total_points, 1);
        assert_eq!(c.max_stroke_width, Limits::default().max_stroke_width);
    }

    #[test]
    fn clamped_keeps_total_at_least_points_per_stroke() {
        let c = Limits {
            max_points_per_stroke: 70_000,
            max_total_points: 10,
            ..Limits::default()
        }
        .clamped();
        assert_eq!(c.max_total_points, 70_000);
        assert_eq!(c.clamped(), c);

        // Per-stroke cap larger than the hard total cap is capped first.
        let c = Limits {
            max_points_per_stroke: HARD_MAX_POINTS_PER_STROKE,
            max_total_points: 123,
            ..Limits::default()
        }
        .clamped();
        assert_eq!(c.max_points_per_stroke, HARD_MAX_POINTS_PER_STROKE);
        assert_eq!(c.max_total_points, HARD_MAX_POINTS_PER_STROKE);
    }

    #[test]
    fn invalid_width_falls_back_to_default() {
        for width in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0, -0.0, 0.0] {
            let c = Limits {
                max_stroke_width: width,
                ..Limits::default()
            }
            .clamped();
            assert_eq!(
                c.max_stroke_width,
                Limits::default().max_stroke_width,
                "width {width:?}"
            );
        }
        let c = Limits {
            max_stroke_width: 512.0,
            ..Limits::default()
        }
        .clamped();
        assert_eq!(c.max_stroke_width, 512.0);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn clamped_is_bounded_and_idempotent(
            pixels in any::<u64>(),
            side in any::<u32>(),
            bytes in any::<usize>(),
            strokes in any::<usize>(),
            per_stroke in any::<usize>(),
            total in any::<usize>(),
            width_bits in any::<u32>(),
        ) {
            let raw = Limits {
                max_image_pixels: pixels,
                max_image_side: side,
                max_png_bytes: bytes,
                max_strokes: strokes,
                max_points_per_stroke: per_stroke,
                max_total_points: total,
                max_stroke_width: f32::from_bits(width_bits),
            };
            let c = raw.clamped();
            prop_assert!((1..=HARD_MAX_IMAGE_PIXELS).contains(&c.max_image_pixels));
            prop_assert!((1..=HARD_MAX_IMAGE_SIDE).contains(&c.max_image_side));
            prop_assert!((1..=HARD_MAX_PNG_BYTES).contains(&c.max_png_bytes));
            prop_assert!((1..=HARD_MAX_STROKES).contains(&c.max_strokes));
            prop_assert!((1..=HARD_MAX_POINTS_PER_STROKE).contains(&c.max_points_per_stroke));
            prop_assert!(c.max_total_points >= c.max_points_per_stroke);
            prop_assert!(c.max_total_points <= HARD_MAX_TOTAL_POINTS);
            prop_assert!(c.max_stroke_width.is_finite());
            prop_assert!(c.max_stroke_width > 0.0);
            prop_assert!(c.max_stroke_width <= HARD_MAX_STROKE_WIDTH);
            prop_assert_eq!(c.clamped(), c);
        }
    }
}
