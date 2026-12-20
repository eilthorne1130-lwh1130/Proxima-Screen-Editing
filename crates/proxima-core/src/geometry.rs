//! Integer crop rectangles and logical-screen display layout math.

use crate::CoreError;

/// Crop rectangle in image pixel coordinates. `w` and `h` are always non-zero
/// once validated by [`normalize_crop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RectI {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl RectI {
    pub fn full(width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 {
            None
        } else {
            Some(Self {
                x: 0,
                y: 0,
                w: width,
                h: height,
            })
        }
    }

    pub fn right(&self) -> u64 {
        u64::from(self.x) + u64::from(self.w)
    }

    pub fn bottom(&self) -> u64 {
        u64::from(self.y) + u64::from(self.h)
    }

    pub fn area(&self) -> u64 {
        u64::from(self.w) * u64::from(self.h)
    }

    pub fn contains(&self, x: u32, y: u32) -> bool {
        u64::from(x) >= u64::from(self.x)
            && u64::from(x) < self.right()
            && u64::from(y) >= u64::from(self.y)
            && u64::from(y) < self.bottom()
    }
}

/// Display geometry (logical pixels) for an image shown on an output.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayLayout {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// Image pixels per logical pixel (for converting stroke widths).
    pub image_per_logical: f64,
}

impl DisplayLayout {
    /// Convert a stage-local logical point into image pixel coordinates.
    ///
    /// Points outside the displayed image map outside the image bounds; this
    /// lets callers decide whether to discard, clamp, or keep the stroke.
    /// Returns `None` for non-finite input or a degenerate layout.
    pub fn logical_to_image(&self, logical_x: f64, logical_y: f64) -> Option<(f64, f64)> {
        if !logical_x.is_finite()
            || !logical_y.is_finite()
            || !self.x.is_finite()
            || !self.y.is_finite()
            || !self.image_per_logical.is_finite()
            || self.image_per_logical <= 0.0
        {
            return None;
        }
        let image_x = (logical_x - self.x) * self.image_per_logical;
        let image_y = (logical_y - self.y) * self.image_per_logical;
        if image_x.is_finite() && image_y.is_finite() {
            Some((image_x, image_y))
        } else {
            None
        }
    }

    /// Convert an image pixel coordinate into a stage-local logical point.
    /// Inverse of [`DisplayLayout::logical_to_image`].
    pub fn image_to_logical(&self, image_x: f64, image_y: f64) -> Option<(f64, f64)> {
        if !image_x.is_finite()
            || !image_y.is_finite()
            || !self.x.is_finite()
            || !self.y.is_finite()
            || !self.image_per_logical.is_finite()
            || self.image_per_logical <= 0.0
        {
            return None;
        }
        let logical_x = self.x + image_x / self.image_per_logical;
        let logical_y = self.y + image_y / self.image_per_logical;
        if logical_x.is_finite() && logical_y.is_finite() {
            Some((logical_x, logical_y))
        } else {
            None
        }
    }
}

/// Clamp an arbitrary crop rectangle to the image. Returns an error when the
/// intersection is empty (e.g. rectangle entirely outside the image), and never
/// returns zero width or height for valid input.
pub fn normalize_crop(
    rect: RectI,
    image_width: u32,
    image_height: u32,
) -> Result<RectI, CoreError> {
    // All arithmetic is done in u64 because `u32::MAX + u32::MAX` overflows u32.
    let image_right = u64::from(image_width);
    let image_bottom = u64::from(image_height);

    let left = u64::from(rect.x).min(image_right);
    let top = u64::from(rect.y).min(image_bottom);
    let right = rect.right().min(image_right);
    let bottom = rect.bottom().min(image_bottom);

    if right <= left || bottom <= top {
        return Err(CoreError::InvalidCrop(format!(
            "裁剪区域与图像（{image_width}×{image_height}）没有交集"
        )));
    }

    Ok(RectI {
        x: left as u32,
        y: top as u32,
        w: (right - left) as u32,
        h: (bottom - top) as u32,
    })
}

/// Compute a centered, never-upscaled display rectangle for an image on an
/// output with the given logical size and fractional scale. Returns `None` for
/// non-finite or non-positive inputs.
///
/// `native_w = image_w / output_scale`, `fit = min(1, logical_w/native_w,
/// logical_h/native_h)`; display size is `native * fit`, centered on the stage.
pub fn compute_display(
    image_width: u32,
    image_height: u32,
    logical_width: f64,
    logical_height: f64,
    output_scale: f64,
) -> Option<DisplayLayout> {
    if image_width == 0 || image_height == 0 {
        return None;
    }
    if !(logical_width.is_finite() && logical_width > 0.0)
        || !(logical_height.is_finite() && logical_height > 0.0)
        || !(output_scale.is_finite() && output_scale > 0.0)
    {
        return None;
    }

    // Native (unscaled) logical size of the image on this output.
    let native_w = f64::from(image_width) / output_scale;
    let native_h = f64::from(image_height) / output_scale;
    if !(native_w.is_finite() && native_w > 0.0 && native_h.is_finite() && native_h > 0.0) {
        return None;
    }

    // Never upscale: fit is capped at 1.0.
    let fit = (logical_width / native_w)
        .min(logical_height / native_h)
        .min(1.0);
    if !(fit.is_finite() && fit > 0.0) {
        return None;
    }

    let w = native_w * fit;
    let h = native_h * fit;
    if !(w.is_finite() && w > 0.0 && h.is_finite() && h > 0.0) {
        return None;
    }

    let x = (logical_width - w) / 2.0;
    let y = (logical_height - h) / 2.0;
    // Image pixels per logical pixel: display width is image_width /
    // image_per_logical, so image_per_logical = output_scale / fit.
    let image_per_logical = output_scale / fit;
    if !(x.is_finite() && y.is_finite() && image_per_logical.is_finite() && image_per_logical > 0.0)
    {
        return None;
    }

    Some(DisplayLayout {
        x,
        y,
        w,
        h,
        image_per_logical,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() <= 1e-9, "{a} != {b}");
    }

    #[test]
    fn normalize_full_image() {
        let r = normalize_crop(
            RectI {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            1920,
            1080,
        )
        .unwrap();
        assert_eq!(
            r,
            RectI {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080
            }
        );
    }

    #[test]
    fn normalize_clamps_overhang() {
        let r = normalize_crop(
            RectI {
                x: 10,
                y: 20,
                w: 100,
                h: 50,
            },
            60,
            40,
        )
        .unwrap();
        assert_eq!(
            r,
            RectI {
                x: 10,
                y: 20,
                w: 50,
                h: 20
            }
        );
    }

    #[test]
    fn normalize_handles_overflowing_fields() {
        // x + w would overflow u32 if computed naively.
        let r = normalize_crop(
            RectI {
                x: u32::MAX - 5,
                y: u32::MAX - 5,
                w: u32::MAX,
                h: u32::MAX,
            },
            100,
            80,
        );
        assert!(matches!(r, Err(CoreError::InvalidCrop(_))));

        let r = normalize_crop(
            RectI {
                x: 50,
                y: 30,
                w: u32::MAX,
                h: u32::MAX,
            },
            100,
            80,
        )
        .unwrap();
        assert_eq!(
            r,
            RectI {
                x: 50,
                y: 30,
                w: 50,
                h: 50
            }
        );
    }

    #[test]
    fn normalize_rejects_empty_intersections() {
        let cases = [
            // zero-size rect
            RectI {
                x: 0,
                y: 0,
                w: 0,
                h: 10,
            },
            RectI {
                x: 0,
                y: 0,
                w: 10,
                h: 0,
            },
            // entirely to the right / below
            RectI {
                x: 100,
                y: 0,
                w: 10,
                h: 10,
            },
            RectI {
                x: 0,
                y: 100,
                w: 10,
                h: 10,
            },
            // touching the right/bottom edge only
            RectI {
                x: 100,
                y: 10,
                w: 5,
                h: 5,
            },
            RectI {
                x: 10,
                y: 100,
                w: 5,
                h: 5,
            },
        ];
        for rect in cases {
            let err = normalize_crop(rect, 100, 100).unwrap_err();
            assert!(matches!(err, CoreError::InvalidCrop(_)), "{rect:?}");
        }
        assert!(matches!(
            normalize_crop(
                RectI {
                    x: 0,
                    y: 0,
                    w: 1,
                    h: 1
                },
                0,
                10
            ),
            Err(CoreError::InvalidCrop(_))
        ));
    }

    #[test]
    fn normalize_one_pixel_crop() {
        let r = normalize_crop(
            RectI {
                x: 99,
                y: 99,
                w: 5,
                h: 5,
            },
            100,
            100,
        )
        .unwrap();
        assert_eq!(
            r,
            RectI {
                x: 99,
                y: 99,
                w: 1,
                h: 1
            }
        );
        assert!(r.contains(99, 99));
        assert!(!r.contains(100, 99));
    }

    #[test]
    fn display_full_hd_on_1600x900_scale_1_2() {
        let l = compute_display(1920, 1080, 1600.0, 900.0, 1.2).unwrap();
        approx(l.x, 0.0);
        approx(l.y, 0.0);
        approx(l.w, 1600.0);
        approx(l.h, 900.0);
        approx(l.image_per_logical, 1.2);
    }

    #[test]
    fn display_4k_downscaled_on_1600x900_scale_1_2() {
        let l = compute_display(3840, 2160, 1600.0, 900.0, 1.2).unwrap();
        approx(l.x, 0.0);
        approx(l.y, 0.0);
        approx(l.w, 1600.0);
        approx(l.h, 900.0);
        approx(l.image_per_logical, 2.4);
    }

    #[test]
    fn display_small_image_centered_and_never_upscaled() {
        let l = compute_display(1200, 600, 1600.0, 900.0, 1.2).unwrap();
        approx(l.x, 300.0);
        approx(l.y, 200.0);
        approx(l.w, 1000.0);
        approx(l.h, 500.0);
        approx(l.image_per_logical, 1.2);

        let l = compute_display(1200, 600, 1600.0, 900.0, 2.0).unwrap();
        approx(l.x, 500.0);
        approx(l.y, 300.0);
        approx(l.w, 600.0);
        approx(l.h, 300.0);
        approx(l.image_per_logical, 2.0);
    }

    #[test]
    fn display_wide_image_fits_by_width() {
        let l = compute_display(4000, 1000, 1600.0, 900.0, 1.0).unwrap();
        approx(l.x, 0.0);
        approx(l.y, 250.0);
        approx(l.w, 1600.0);
        approx(l.h, 400.0);
        approx(l.image_per_logical, 2.5);
    }

    #[test]
    fn display_mapping_round_trips() {
        let l = compute_display(1920, 1080, 1600.0, 900.0, 1.2).unwrap();
        let (ix, iy) = l.logical_to_image(800.0, 450.0).unwrap();
        approx(ix, 960.0);
        approx(iy, 540.0);
        let (lx, ly) = l.image_to_logical(ix, iy).unwrap();
        approx(lx, 800.0);
        approx(ly, 450.0);

        let l = compute_display(1200, 600, 1600.0, 900.0, 1.2).unwrap();
        let (lx, ly) = l.image_to_logical(0.0, 0.0).unwrap();
        approx(lx, 300.0);
        approx(ly, 200.0);
        let (ix, iy) = l.logical_to_image(300.0, 200.0).unwrap();
        approx(ix, 0.0);
        approx(iy, 0.0);
        assert!(l.logical_to_image(f64::NAN, 0.0).is_none());
        assert!(l.image_to_logical(f64::INFINITY, 0.0).is_none());
    }

    #[test]
    fn display_rejects_invalid_inputs() {
        assert!(compute_display(0, 10, 100.0, 100.0, 1.0).is_none());
        assert!(compute_display(10, 0, 100.0, 100.0, 1.0).is_none());
        assert!(compute_display(10, 10, 0.0, 100.0, 1.0).is_none());
        assert!(compute_display(10, 10, 100.0, 0.0, 1.0).is_none());
        assert!(compute_display(10, 10, -1.0, 100.0, 1.0).is_none());
        assert!(compute_display(10, 10, 100.0, 100.0, 0.0).is_none());
        assert!(compute_display(10, 10, 100.0, 100.0, -1.0).is_none());
        assert!(compute_display(10, 10, f64::NAN, 100.0, 1.0).is_none());
        assert!(compute_display(10, 10, 100.0, f64::INFINITY, 1.0).is_none());
        assert!(compute_display(10, 10, 100.0, 100.0, f64::NAN).is_none());
        assert!(compute_display(10, 10, 100.0, 100.0, f64::INFINITY).is_none());
        assert!(compute_display(1, 1, 100.0, 100.0, f64::from_bits(1)).is_none());
        assert!(
            compute_display(u32::MAX, u32::MAX, f64::MAX, f64::MAX, f64::from_bits(1)).is_none()
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn normalize_is_idempotent_and_bounded(
            x in any::<u32>(),
            y in any::<u32>(),
            w in any::<u32>(),
            h in any::<u32>(),
            iw in 1u32..=5000,
            ih in 1u32..=5000,
        ) {
            let rect = RectI { x, y, w, h };
            match normalize_crop(rect, iw, ih) {
                Ok(n) => {
                    prop_assert!(n.x >= rect.x || u64::from(n.x) == u64::from(iw));
                    prop_assert!(n.y >= rect.y || u64::from(n.y) == u64::from(ih));
                    prop_assert!(n.w >= 1);
                    prop_assert!(n.h >= 1);
                    prop_assert!(u64::from(n.x) + u64::from(n.w) <= u64::from(iw));
                    prop_assert!(u64::from(n.y) + u64::from(n.h) <= u64::from(ih));
                    prop_assert!(u64::from(n.x) >= u64::from(rect.x));
                    prop_assert!(u64::from(n.y) >= u64::from(rect.y));
                    prop_assert!(n.right() <= rect.right());
                    prop_assert!(n.bottom() <= rect.bottom());
                    prop_assert_eq!(normalize_crop(n, iw, ih).unwrap(), n);
                }
                Err(e) => {
                    prop_assert!(matches!(e, CoreError::InvalidCrop(_)));
                    let empty = w == 0
                        || h == 0
                        || u64::from(x) >= u64::from(iw)
                        || u64::from(y) >= u64::from(ih);
                    prop_assert!(empty);
                }
            }
        }

        #[test]
        fn display_layout_is_finite_and_never_upscales(
            iw in 1u32..=8000,
            ih in 1u32..=8000,
            lw in 1.0f64..=4000.0,
            lh in 1.0f64..=4000.0,
            scale in 0.5f64..=4.0,
        ) {
            let l = compute_display(iw, ih, lw, lh, scale).unwrap();
            prop_assert!(l.x.is_finite() && l.y.is_finite());
            prop_assert!(l.w.is_finite() && l.w > 0.0);
            prop_assert!(l.h.is_finite() && l.h > 0.0);
            prop_assert!(l.w <= lw + 1e-9);
            prop_assert!(l.h <= lh + 1e-9);
            let native_w = f64::from(iw) / scale;
            let native_h = f64::from(ih) / scale;
            prop_assert!(l.w <= native_w + 1e-9);
            prop_assert!(l.h <= native_h + 1e-9);
            prop_assert!(l.x >= -1e-9 && l.y >= -1e-9);
            // Centered on the stage.
            prop_assert!((l.x * 2.0 + l.w - lw).abs() <= 1e-9 * lw.max(1.0));
            prop_assert!((l.y * 2.0 + l.h - lh).abs() <= 1e-9 * lh.max(1.0));
            // Aspect ratio preserved.
            let img_aspect = f64::from(iw) / f64::from(ih);
            let disp_aspect = l.w / l.h;
            prop_assert!((img_aspect - disp_aspect).abs() <= 1e-9 * img_aspect.max(1.0));
            // Mapping is consistent with the displayed size.
            let (ix, iy) = l.logical_to_image(l.x + l.w, l.y + l.h).unwrap();
            prop_assert!((ix - f64::from(iw)).abs() <= 1e-6 * f64::from(iw));
            prop_assert!((iy - f64::from(ih)).abs() <= 1e-6 * f64::from(ih));
            let (lx, ly) = l.image_to_logical(0.0, 0.0).unwrap();
            prop_assert!((lx - l.x).abs() <= 1e-9 * lw.max(1.0));
            prop_assert!((ly - l.y).abs() <= 1e-9 * lh.max(1.0));
        }
    }
}
