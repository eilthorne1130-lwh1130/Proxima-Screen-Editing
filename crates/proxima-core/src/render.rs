//! Rasterizes strokes over an image and crops the result.

use crate::geometry::normalize_crop;
use crate::limits::{
    HARD_MAX_IMAGE_PIXELS, HARD_MAX_IMAGE_SIDE, HARD_MAX_STROKES, HARD_MAX_TOTAL_POINTS,
};
use crate::stroke::StrokePoint;
use crate::{CoreError, Limits, RectI, RgbaImage, Stroke};
use tiny_skia::{FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Transform};

/// Composite `strokes` (in order) over `image`, then extract `crop`. Rendering
/// happens at crop size so memory use is bounded by the output, not the source.
/// Stroke anti-aliasing uses round caps and round joins; a single-point stroke
/// renders as a filled circle of diameter `width`.
pub fn render_cropped(
    image: &RgbaImage,
    crop: RectI,
    strokes: &[Stroke],
) -> Result<RgbaImage, CoreError> {
    let crop = normalize_crop(crop, image.width(), image.height())?;

    // Validate every stroke before allocating or drawing anything. The hard
    // ceilings are used because `render_cropped` has no caller-supplied limits;
    // this accepts everything a clamped `Document` could hold while still
    // bounding direct calls.
    let hard = Limits::hard();
    if strokes.len() > HARD_MAX_STROKES {
        return Err(CoreError::LimitsExceeded(format!(
            "笔迹数量 {} 超过上限 {HARD_MAX_STROKES}",
            strokes.len()
        )));
    }
    let mut total_points = 0usize;
    for stroke in strokes {
        let points = stroke.validate(&hard)?;
        total_points = total_points
            .checked_add(points)
            .ok_or_else(|| CoreError::LimitsExceeded("笔迹总点数溢出".to_owned()))?;
        if total_points > HARD_MAX_TOTAL_POINTS {
            return Err(CoreError::LimitsExceeded(format!(
                "笔迹总点数 {total_points} 超过上限 {HARD_MAX_TOTAL_POINTS}"
            )));
        }
    }

    // Output memory is bounded by the crop rectangle.
    if crop.w > HARD_MAX_IMAGE_SIDE || crop.h > HARD_MAX_IMAGE_SIDE {
        return Err(CoreError::LimitsExceeded(format!(
            "裁剪输出尺寸 {}×{} 超过单边上限 {HARD_MAX_IMAGE_SIDE} 像素",
            crop.w, crop.h
        )));
    }
    if crop.area() > HARD_MAX_IMAGE_PIXELS {
        return Err(CoreError::LimitsExceeded(format!(
            "裁剪输出像素数 {} 超过上限 {HARD_MAX_IMAGE_PIXELS}",
            crop.area()
        )));
    }

    let row_bytes = usize::try_from(u64::from(crop.w) * 4)
        .map_err(|_| CoreError::LimitsExceeded("裁剪输出行过大".to_owned()))?;
    let out_len = row_bytes
        .checked_mul(crop.h as usize)
        .ok_or_else(|| CoreError::LimitsExceeded("裁剪输出缓冲区过大".to_owned()))?;

    if strokes.is_empty() {
        let out = copy_crop_rows(image, crop, row_bytes, out_len)?;
        return RgbaImage::from_rgba(crop.w, crop.h, out);
    }

    let mut overlay = Pixmap::new(crop.w, crop.h)
        .ok_or_else(|| CoreError::LimitsExceeded("无法分配笔迹渲染缓冲区".to_owned()))?;

    let offset_x = crop.x as f32;
    let offset_y = crop.y as f32;
    for stroke in strokes {
        let mut paint = Paint::default();
        paint.set_color_rgba8(stroke.color.r, stroke.color.g, stroke.color.b, 0xff);
        paint.anti_alias = true;

        let Some(path) = build_stroke_path(stroke, offset_x, offset_y) else {
            continue;
        };

        if is_degenerate_dot(&stroke.points) {
            // Single-point (or all-coincident) stroke: filled circle of
            // diameter `width`, identical to a round-capped zero-length line.
            overlay.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        } else {
            let sk_stroke = tiny_skia::Stroke {
                width: stroke.width,
                miter_limit: 4.0,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                dash: None,
            };
            overlay.stroke_path(&path, &paint, &sk_stroke, Transform::identity(), None);
        }
    }

    composite_overlay(image, crop, &overlay, row_bytes, out_len)
}

/// True when every point is identical (including a single-point stroke).
pub(crate) fn is_degenerate_dot(points: &[StrokePoint]) -> bool {
    let Some(first) = points.first() else {
        return false;
    };
    points.iter().all(|p| p.x == first.x && p.y == first.y)
}

/// Build a path in crop-local coordinates.
///
/// Smoothing matches the QML preview exactly:
/// - 0 points: no path
/// - 1 point (or all points coincident): a circle of radius `width / 2`
/// - 2 points: a straight line
/// - n >= 3 points: `moveTo(p0)`; for `i` in `1..=n-2`,
///   `quadTo(p[i], midpoint(p[i], p[i+1]))`; `lineTo(p[n-1])`.
///
/// Points are shifted by `(-offset_x, -offset_y)` so the path lives in output
/// space; points outside the crop are left for tiny-skia's clipper to handle.
pub(crate) fn build_stroke_path(stroke: &Stroke, offset_x: f32, offset_y: f32) -> Option<Path> {
    let first = *stroke.points.first()?;
    let first_local = StrokePoint {
        x: first.x - offset_x,
        y: first.y - offset_y,
    };

    if is_degenerate_dot(&stroke.points) {
        return PathBuilder::from_circle(first_local.x, first_local.y, stroke.width * 0.5);
    }

    let mut builder = PathBuilder::new();
    builder.move_to(first_local.x, first_local.y);
    let n = stroke.points.len();
    if n == 2 {
        let last = stroke.points[1];
        builder.line_to(last.x - offset_x, last.y - offset_y);
    } else {
        for i in 1..n - 1 {
            let control = stroke.points[i];
            let next = stroke.points[i + 1];
            let cx = control.x - offset_x;
            let cy = control.y - offset_y;
            let nx = next.x - offset_x;
            let ny = next.y - offset_y;
            let mid_x = (cx + nx) * 0.5;
            let mid_y = (cy + ny) * 0.5;
            builder.quad_to(cx, cy, mid_x, mid_y);
        }
        let last = stroke.points[n - 1];
        builder.line_to(last.x - offset_x, last.y - offset_y);
    }
    builder.finish()
}

/// Composite a premultiplied RGBA overlay pixel over a straight-alpha RGBA
/// source pixel, returning straight-alpha RGBA.
///
/// The source pixel is returned bit-exactly when the overlay is transparent,
/// so semi-transparent screenshot content is never routed through a lossy
/// premultiply/unpremultiply round trip.
pub(crate) fn composite_over_straight(src: [u8; 4], overlay_premul: [u8; 4]) -> [u8; 4] {
    let [sr, sg, sb, sa] = src;
    let [or, og, ob, oa] = overlay_premul;

    if oa == 0 {
        return src;
    }
    if oa == 255 {
        // Fully opaque overlay: the straight color equals the premultiplied one.
        return [or, og, ob, 0xff];
    }

    let ao = f64::from(oa);
    let as_ = f64::from(sa);
    let inv = 255.0 - ao;
    // out_a (0..255 scale) = ao + sa*(255-ao)/255
    let out_a_num = ao * 255.0 + as_ * inv; // 1..=65025
    let out_a = (out_a_num / 255.0).round().clamp(0.0, 255.0) as u8;

    let channel = |overlay_premul_channel: u8, source_straight: u8| -> u8 {
        // Premultiplied output (0..255 scale) = po + s * sa/255 * (255-ao)/255.
        // Straight output = premul_out / (out_a / 255).
        let premul =
            f64::from(overlay_premul_channel) + f64::from(source_straight) * as_ * inv / 65025.0;
        let straight = premul * 65025.0 / out_a_num;
        straight.round().clamp(0.0, 255.0) as u8
    };

    [channel(or, sr), channel(og, sg), channel(ob, sb), out_a]
}

fn crop_row_range(
    image: &RgbaImage,
    crop: RectI,
    row: u32,
    row_bytes: usize,
) -> Option<(usize, usize)> {
    let offset = (u64::from(crop.y) + u64::from(row))
        .checked_mul(u64::from(image.width()))?
        .checked_add(u64::from(crop.x))?
        .checked_mul(4)?;
    let start = usize::try_from(offset).ok()?;
    let end = start.checked_add(row_bytes)?;
    if end <= image.data().len() {
        Some((start, end))
    } else {
        None
    }
}

fn copy_crop_rows(
    image: &RgbaImage,
    crop: RectI,
    row_bytes: usize,
    out_len: usize,
) -> Result<Vec<u8>, CoreError> {
    let mut out = vec![0u8; out_len];
    for y in 0..crop.h {
        let (start, end) = crop_row_range(image, crop, y, row_bytes)
            .ok_or_else(|| CoreError::InvalidImage("裁剪区域超出图像范围".to_owned()))?;
        let src_row = image
            .data()
            .get(start..end)
            .ok_or_else(|| CoreError::InvalidImage("裁剪区域超出图像范围".to_owned()))?;
        let dst_start = y as usize * row_bytes;
        let Some(dst_row) = out.get_mut(dst_start..dst_start + row_bytes) else {
            return Err(CoreError::InvalidImage("输出缓冲区过小".to_owned()));
        };
        dst_row.copy_from_slice(src_row);
    }
    Ok(out)
}

fn composite_overlay(
    image: &RgbaImage,
    crop: RectI,
    overlay: &Pixmap,
    row_bytes: usize,
    out_len: usize,
) -> Result<RgbaImage, CoreError> {
    let src_data = image.data();
    let overlay_data = overlay.data();
    let mut out = vec![0u8; out_len];

    for y in 0..crop.h {
        let (src_start, src_end) = crop_row_range(image, crop, y, row_bytes)
            .ok_or_else(|| CoreError::InvalidImage("裁剪区域超出图像范围".to_owned()))?;
        let src_row = src_data
            .get(src_start..src_end)
            .ok_or_else(|| CoreError::InvalidImage("裁剪区域超出图像范围".to_owned()))?;
        let row_start = y as usize * row_bytes;
        let row_end = row_start + row_bytes;
        let ov_row = overlay_data
            .get(row_start..row_end)
            .ok_or_else(|| CoreError::InvalidImage("笔迹图层大小异常".to_owned()))?;
        let out_row = out
            .get_mut(row_start..row_end)
            .ok_or_else(|| CoreError::InvalidImage("输出缓冲区过小".to_owned()))?;

        if ov_row.as_chunks::<4>().0.iter().all(|px| px[3] == 0) {
            out_row.copy_from_slice(src_row);
            continue;
        }

        for ((s, o), d) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(ov_row.as_chunks::<4>().0.iter())
            .zip(out_row.as_chunks_mut::<4>().0.iter_mut())
        {
            let px = composite_over_straight(*s, *o);
            d.copy_from_slice(&px);
        }
    }

    RgbaImage::from_rgba(crop.w, crop.h, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stroke::RgbColor;
    use proptest::prelude::*;
    use tiny_skia::PathSegment;

    const RED: RgbColor = RgbColor { r: 255, g: 0, b: 0 };
    const BLUE: RgbColor = RgbColor { r: 0, g: 0, b: 255 };

    fn solid(width: u32, height: u32, pixel: [u8; 4]) -> RgbaImage {
        let mut data = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            data.extend_from_slice(&pixel);
        }
        RgbaImage::from_rgba(width, height, data).unwrap()
    }

    fn pt(x: f32, y: f32) -> StrokePoint {
        StrokePoint { x, y }
    }

    fn stroke(color: RgbColor, width: f32, points: Vec<StrokePoint>) -> Stroke {
        Stroke {
            color,
            width,
            points,
        }
    }

    fn full_crop(image: &RgbaImage) -> RectI {
        RectI {
            x: 0,
            y: 0,
            w: image.width(),
            h: image.height(),
        }
    }

    #[test]
    fn golden_single_point_dot() {
        let source = solid(32, 32, [255, 255, 255, 255]);
        let s = stroke(RED, 8.0, vec![pt(16.0, 16.0)]);
        let out = render_cropped(&source, full_crop(&source), &[s]).unwrap();
        assert_eq!(out.width(), 32);
        assert_eq!(out.height(), 32);
        // Center and near-center pixels are fully covered.
        assert_eq!(out.pixel(16, 16), Some([255, 0, 0, 255]));
        assert_eq!(out.pixel(15, 15), Some([255, 0, 0, 255]));
        // Far corners are untouched, bit-exact.
        assert_eq!(out.pixel(0, 0), Some([255, 255, 255, 255]));
        assert_eq!(out.pixel(31, 31), Some([255, 255, 255, 255]));
        // Some pixels must be anti-aliased between red and white.
        let mut blended = 0usize;
        for y in 0..32 {
            for x in 0..32 {
                let p = out.pixel(x, y).unwrap();
                if p[0] == 255 && p[1] > 0 && p[1] < 255 && p[2] == p[1] {
                    blended += 1;
                }
            }
        }
        assert!(blended > 0, "expected anti-aliased edge pixels");
        // Source is never mutated.
        assert_eq!(source.pixel(16, 16), Some([255, 255, 255, 255]));
    }

    #[test]
    fn single_point_dot_is_round_not_square() {
        // A dot of diameter 8 centered at (16,16): the diagonal corner of a
        // bounding square, e.g. (12.5, 12.5), lies outside radius 4.
        let source = solid(32, 32, [0, 0, 0, 0]);
        let s = stroke(RED, 8.0, vec![pt(16.0, 16.0)]);
        let out = render_cropped(&source, full_crop(&source), &[s]).unwrap();
        // Pixel (12,12) has its center at (12.5,12.5), ~4.95 px from center.
        assert_eq!(out.pixel(12, 12), Some([0, 0, 0, 0]));
        // Pixel (16,16) is fully covered.
        assert_eq!(out.pixel(16, 16), Some([255, 0, 0, 255]));
    }

    #[test]
    fn all_coincident_points_render_as_dot() {
        let source = solid(16, 16, [255, 255, 255, 255]);
        let s = stroke(RED, 6.0, vec![pt(8.0, 8.0), pt(8.0, 8.0), pt(8.0, 8.0)]);
        let out = render_cropped(&source, full_crop(&source), &[s]).unwrap();
        assert_eq!(out.pixel(8, 8), Some([255, 0, 0, 255]));
    }

    #[test]
    fn straight_line_between_two_points() {
        let source = solid(20, 20, [255, 255, 255, 255]);
        let s = stroke(BLUE, 4.0, vec![pt(4.0, 10.0), pt(16.0, 10.0)]);
        let out = render_cropped(&source, full_crop(&source), &[s]).unwrap();
        // The line covers y in [8, 12) on the interior, so (10,10) is exact.
        assert_eq!(out.pixel(10, 10), Some([0, 0, 255, 255]));
        assert_eq!(out.pixel(10, 9), Some([0, 0, 255, 255]));
        // Far above the stroke stays white.
        assert_eq!(out.pixel(10, 2), Some([255, 255, 255, 255]));
        // Round cap extends beyond the endpoints: the cap circle centered at
        // (4,10) with radius 2 reaches x = 2.
        assert_eq!(out.pixel(0, 10), Some([255, 255, 255, 255]));
        let cap = out.pixel(2, 10).unwrap();
        assert!(cap[0] < 255 && cap[2] > 0, "round cap pixel: {cap:?}");
    }

    #[test]
    fn smoothing_path_segments_match_qml_midpoint_formula() {
        let s = stroke(
            RED,
            2.0,
            vec![pt(10.0, 10.0), pt(20.0, 4.0), pt(30.0, 12.0), pt(40.0, 6.0)],
        );
        let path = build_stroke_path(&s, 5.0, 2.0).unwrap();
        let segs: Vec<PathSegment> = path.segments().collect();
        assert_eq!(segs.len(), 4);
        match segs[0] {
            PathSegment::MoveTo(p) => {
                assert!((p.x - 5.0).abs() < 1e-6 && (p.y - 8.0).abs() < 1e-6);
            }
            other => panic!("expected MoveTo, got {other:?}"),
        }
        // i = 1: control p1=(15,2), midpoint of p1 and p2=(25,10) => (20,6)
        match segs[1] {
            PathSegment::QuadTo(c, end) => {
                assert!((c.x - 15.0).abs() < 1e-6 && (c.y - 2.0).abs() < 1e-6);
                assert!((end.x - 20.0).abs() < 1e-6 && (end.y - 6.0).abs() < 1e-6);
            }
            other => panic!("expected QuadTo, got {other:?}"),
        }
        // i = 2: control p2=(25,10), midpoint of p2 and p3=(35,4) => (30,7)
        match segs[2] {
            PathSegment::QuadTo(c, end) => {
                assert!((c.x - 25.0).abs() < 1e-6 && (c.y - 10.0).abs() < 1e-6);
                assert!((end.x - 30.0).abs() < 1e-6 && (end.y - 7.0).abs() < 1e-6);
            }
            other => panic!("expected QuadTo, got {other:?}"),
        }
        match segs[3] {
            PathSegment::LineTo(p) => {
                assert!((p.x - 35.0).abs() < 1e-6 && (p.y - 4.0).abs() < 1e-6);
            }
            other => panic!("expected LineTo, got {other:?}"),
        }
    }

    #[test]
    fn smoothing_three_points_uses_single_quadratic() {
        let s = stroke(RED, 2.0, vec![pt(0.0, 0.0), pt(10.0, 10.0), pt(20.0, 0.0)]);
        let path = build_stroke_path(&s, 0.0, 0.0).unwrap();
        let segs: Vec<PathSegment> = path.segments().collect();
        assert_eq!(segs.len(), 3);
        assert!(matches!(segs[0], PathSegment::MoveTo(_)));
        match segs[1] {
            PathSegment::QuadTo(c, end) => {
                assert!((c.x - 10.0).abs() < 1e-6 && (c.y - 10.0).abs() < 1e-6);
                assert!((end.x - 15.0).abs() < 1e-6 && (end.y - 5.0).abs() < 1e-6);
            }
            other => panic!("expected QuadTo, got {other:?}"),
        }
        match segs[2] {
            PathSegment::LineTo(p) => {
                assert!((p.x - 20.0).abs() < 1e-6 && (p.y - 0.0).abs() < 1e-6);
            }
            other => panic!("expected LineTo, got {other:?}"),
        }
    }

    #[test]
    fn two_point_path_is_straight() {
        let s = stroke(RED, 2.0, vec![pt(1.0, 2.0), pt(5.0, 6.0)]);
        let path = build_stroke_path(&s, 1.0, 2.0).unwrap();
        let segs: Vec<PathSegment> = path.segments().collect();
        assert_eq!(segs.len(), 2);
        match segs[0] {
            PathSegment::MoveTo(p) => assert!(p.x == 0.0 && p.y == 0.0),
            other => panic!("expected MoveTo, got {other:?}"),
        }
        match segs[1] {
            PathSegment::LineTo(p) => assert!((p.x - 4.0).abs() < 1e-6 && (p.y - 4.0).abs() < 1e-6),
            other => panic!("expected LineTo, got {other:?}"),
        }
    }

    #[test]
    fn stroke_order_later_stroke_wins() {
        let source = solid(16, 16, [255, 255, 255, 255]);
        let red = stroke(RED, 8.0, vec![pt(8.0, 8.0)]);
        let blue = stroke(BLUE, 8.0, vec![pt(8.0, 8.0)]);
        let out =
            render_cropped(&source, full_crop(&source), &[red.clone(), blue.clone()]).unwrap();
        assert_eq!(out.pixel(8, 8), Some([0, 0, 255, 255]));

        let out = render_cropped(&source, full_crop(&source), &[blue, red]).unwrap();
        assert_eq!(out.pixel(8, 8), Some([255, 0, 0, 255]));
    }

    #[test]
    fn no_strokes_returns_exact_crop_preserving_semi_transparent_pixels() {
        let mut data = Vec::new();
        for y in 0..5u32 {
            for x in 0..6u32 {
                data.extend_from_slice(&[
                    (x * 40) as u8,
                    (y * 50) as u8,
                    (x * 7 + y * 11) as u8,
                    match (x + y) % 4 {
                        0 => 0,
                        1 => 1,
                        2 => 128,
                        _ => 255,
                    },
                ]);
            }
        }
        let source = RgbaImage::from_rgba(6, 5, data).unwrap();
        let crop = RectI {
            x: 2,
            y: 1,
            w: 3,
            h: 2,
        };
        let out = render_cropped(&source, crop, &[]).unwrap();
        assert_eq!(out.width(), 3);
        assert_eq!(out.height(), 2);
        for y in 0..2 {
            for x in 0..3 {
                assert_eq!(
                    out.pixel(x, y),
                    source.pixel(x + 2, y + 1),
                    "pixel ({x},{y})"
                );
            }
        }
    }

    #[test]
    fn overhanging_crop_is_clamped() {
        let source = solid(6, 5, [12, 34, 56, 78]);
        let out = render_cropped(
            &source,
            RectI {
                x: 4,
                y: 3,
                w: 100,
                h: 100,
            },
            &[],
        )
        .unwrap();
        assert_eq!(out.width(), 2);
        assert_eq!(out.height(), 2);
        assert_eq!(out.pixel(0, 0), Some([12, 34, 56, 78]));
    }

    #[test]
    fn invalid_crop_is_rejected() {
        let source = solid(10, 10, [0, 0, 0, 255]);
        let err = render_cropped(
            &source,
            RectI {
                x: 10,
                y: 0,
                w: 5,
                h: 5,
            },
            &[],
        )
        .unwrap_err();
        assert!(matches!(err, CoreError::InvalidCrop(_)));
    }

    #[test]
    fn crop_offset_maps_stroke_to_output_coordinates() {
        let source = solid(100, 100, [255, 255, 255, 255]);
        let crop = RectI {
            x: 20,
            y: 30,
            w: 40,
            h: 30,
        };
        // Stroke centered at image (25, 35) => crop-local (5, 5).
        let s = stroke(RED, 6.0, vec![pt(25.0, 35.0)]);
        let out = render_cropped(&source, crop, &[s]).unwrap();
        assert_eq!(out.width(), 40);
        assert_eq!(out.height(), 30);
        assert_eq!(out.pixel(5, 5), Some([255, 0, 0, 255]));
        assert_eq!(out.pixel(25, 15), Some([255, 255, 255, 255]));
    }

    #[test]
    fn stroke_outside_crop_leaves_output_bit_exact() {
        let mut data = Vec::new();
        for y in 0..8u32 {
            for x in 0..8u32 {
                data.extend_from_slice(&[(x * 30) as u8, (y * 30) as u8, 7, 128]);
            }
        }
        let source = RgbaImage::from_rgba(8, 8, data).unwrap();
        let crop = RectI {
            x: 1,
            y: 2,
            w: 4,
            h: 4,
        };
        let dot = stroke(RED, 8.0, vec![pt(100.0, 100.0)]);
        let far_line = stroke(BLUE, 8.0, vec![pt(-500.0, -500.0), pt(-400.0, -600.0)]);
        let out = render_cropped(&source, crop, &[dot, far_line]).unwrap();
        let reference = render_cropped(&source, crop, &[]).unwrap();
        assert_eq!(out, reference);
    }

    #[test]
    fn line_crossing_crop_boundary_is_clipped_safely() {
        let source = solid(32, 32, [255, 255, 255, 255]);
        let crop = RectI {
            x: 8,
            y: 8,
            w: 16,
            h: 16,
        };
        // Horizontal line at image y = 16 across the whole crop, starting far
        // to the left (outside), ending far to the right (outside).
        let s = stroke(RED, 4.0, vec![pt(-100.0, 16.0), pt(200.0, 16.0)]);
        let out = render_cropped(&source, crop, &[s]).unwrap();
        assert_eq!(out.width(), 16);
        assert_eq!(out.height(), 16);
        // Crop-local y = 8 corresponds to image y = 16.
        for x in 0..16 {
            assert_eq!(out.pixel(x, 8), Some([255, 0, 0, 255]), "x={x}");
        }
        assert_eq!(out.pixel(8, 0), Some([255, 255, 255, 255]));
    }

    #[test]
    fn extreme_valid_coordinates_clip_without_panicking() {
        let source = solid(16, 16, [255, 255, 255, 255]);
        let crop = RectI {
            x: 0,
            y: 0,
            w: 16,
            h: 16,
        };
        let far_dot = stroke(RED, 10.0, vec![pt(1_000_000.0, -1_000_000.0)]);
        let diagonal = stroke(
            BLUE,
            3.0,
            vec![pt(-1_000_000.0, -1_000_000.0), pt(1_000_000.0, 1_000_000.0)],
        );
        let out = render_cropped(&source, crop, &[far_dot, diagonal]).unwrap();
        assert_eq!(out.width(), 16);
        // The diagonal passes through the center; some pixel near (8,8)
        // should be tinted blue.
        let mut tinted = 0;
        for y in 0..16 {
            for x in 0..16 {
                let p = out.pixel(x, y).unwrap();
                if p[2] == 255 && p[0] < 255 {
                    tinted += 1;
                }
            }
        }
        assert!(tinted > 0, "diagonal line should be visible");
    }

    #[test]
    fn overlay_fully_covers_semi_transparent_source() {
        let source = solid(8, 8, [255, 0, 0, 128]);
        let s = stroke(BLUE, 40.0, vec![pt(4.0, 4.0)]);
        let out = render_cropped(&source, full_crop(&source), &[s]).unwrap();
        // Radius 20 from (4,4) covers the whole 8x8 canvas completely.
        for y in 0..8 {
            for x in 0..8 {
                assert_eq!(out.pixel(x, y), Some([0, 0, 255, 255]), "({x},{y})");
            }
        }
    }

    #[test]
    fn untouched_semi_transparent_pixels_are_not_darkened() {
        // Deliberately awkward low-alpha colors that suffer from a lossy
        // premultiply/unpremultiply round trip.
        let pixels = [
            [200, 100, 50, 1],
            [13, 250, 7, 2],
            [255, 128, 0, 128],
            [1, 2, 3, 254],
        ];
        // 8x4: left 4 columns are the awkward pixels; right 4 columns are white.
        let mut arranged = Vec::new();
        for _y in 0..4 {
            for _rep in 0..2 {
                for p in pixels {
                    arranged.extend_from_slice(&p);
                }
            }
        }
        let source = RgbaImage::from_rgba(8, 4, arranged).unwrap();
        // Paint a small dot centred on the centre of pixel (7, 2).
        let s = stroke(RED, 2.0, vec![pt(7.5, 2.5)]);
        let out = render_cropped(&source, full_crop(&source), &[s]).unwrap();
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(out.pixel(x, y), source.pixel(x, y), "({x},{y})");
            }
        }
        // And the covered right-side center pixel is the opaque stroke color.
        assert_eq!(out.pixel(7, 2), Some([255, 0, 0, 255]));
    }

    #[test]
    fn composite_golden_values() {
        // Opaque overlay replaces everything.
        assert_eq!(
            composite_over_straight([10, 20, 30, 40], [200, 100, 50, 255]),
            [200, 100, 50, 255]
        );
        // Transparent overlay leaves source untouched.
        assert_eq!(
            composite_over_straight([10, 20, 30, 40], [0, 0, 0, 0]),
            [10, 20, 30, 40]
        );
        // 50% red over opaque blue => red 128, blue 127.
        assert_eq!(
            composite_over_straight([0, 0, 255, 255], [128, 0, 0, 128]),
            [128, 0, 127, 255]
        );
        // 50% red over 50% blue.
        assert_eq!(
            composite_over_straight([0, 0, 255, 128], [128, 0, 0, 128]),
            [170, 0, 85, 192]
        );
        // 50% overlay over transparent backing unpremultiplies to the full color.
        assert_eq!(
            composite_over_straight([1, 2, 3, 0], [128, 64, 0, 128]),
            [255, 128, 0, 128]
        );
    }

    #[test]
    fn render_rejects_invalid_strokes_and_limits() {
        let source = solid(8, 8, [0, 0, 0, 255]);
        let crop = full_crop(&source);

        let empty = stroke(RED, 2.0, Vec::new());
        assert!(matches!(
            render_cropped(&source, crop, &[empty]),
            Err(CoreError::InvalidStroke(_))
        ));

        let bad_coord = stroke(RED, 2.0, vec![pt(f32::NAN, 1.0)]);
        assert!(matches!(
            render_cropped(&source, crop, &[bad_coord]),
            Err(CoreError::InvalidStroke(_))
        ));

        let too_far = stroke(RED, 2.0, vec![pt(1_000_001.0, 0.0)]);
        assert!(matches!(
            render_cropped(&source, crop, &[too_far]),
            Err(CoreError::InvalidStroke(_))
        ));

        let too_wide = stroke(RED, 1025.0, vec![pt(1.0, 1.0)]);
        assert!(matches!(
            render_cropped(&source, crop, &[too_wide]),
            Err(CoreError::LimitsExceeded(_))
        ));

        let zero_width = stroke(RED, 0.0, vec![pt(1.0, 1.0)]);
        assert!(matches!(
            render_cropped(&source, crop, &[zero_width]),
            Err(CoreError::InvalidStroke(_))
        ));

        // Later invalid stroke prevents any output even after valid ones.
        let good = stroke(RED, 2.0, vec![pt(1.0, 1.0)]);
        let bad = stroke(RED, 2.0, vec![pt(f32::INFINITY, 1.0)]);
        assert!(render_cropped(&source, crop, &[good, bad]).is_err());
    }

    #[test]
    fn one_by_one_image_and_crop() {
        let source = RgbaImage::from_rgba(1, 1, vec![10, 20, 30, 128]).unwrap();
        let crop = full_crop(&source);
        let out = render_cropped(&source, crop, &[]).unwrap();
        assert_eq!(out, source);

        let out = render_cropped(&source, crop, &[stroke(RED, 4.0, vec![pt(0.5, 0.5)])]).unwrap();
        assert_eq!(out.pixel(0, 0), Some([255, 0, 0, 255]));

        // 1x1 crop of a larger image.
        let big = solid(10, 10, [9, 8, 7, 255]);
        let one = RectI {
            x: 3,
            y: 4,
            w: 1,
            h: 1,
        };
        let out = render_cropped(&big, one, &[]).unwrap();
        assert_eq!(out.width(), 1);
        assert_eq!(out.height(), 1);
        assert_eq!(out.pixel(0, 0), Some([9, 8, 7, 255]));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn composite_invariants(
            src in any::<[u8; 4]>(),
            oa in 0u8..=255,
            or_ratio in 0.0f32..=1.0,
            og_ratio in 0.0f32..=1.0,
            ob_ratio in 0.0f32..=1.0,
        ) {
            // Build a valid premultiplied overlay pixel (channels <= alpha).
            let scale = |r: f32| -> u8 { (r * f32::from(oa)).round() as u8 };
            let overlay = [scale(or_ratio), scale(og_ratio), scale(ob_ratio), oa];
            let out = composite_over_straight(src, overlay);
            let expected_a = (f64::from(oa)
                + f64::from(src[3]) * (255.0 - f64::from(oa)) / 255.0)
                .round()
                .clamp(0.0, 255.0) as u8;
            prop_assert_eq!(out[3], expected_a);
            if oa == 0 {
                prop_assert_eq!(out, src);
            }
            if oa == 255 {
                prop_assert_eq!(out, [overlay[0], overlay[1], overlay[2], 255]);
            }
            if src[3] == 255 {
                prop_assert_eq!(out[3], 255);
            }
            prop_assert!(out[3] >= src[3]);
        }

        #[test]
        fn render_never_panics_and_returns_crop_size(
            iw in 1u32..=24,
            ih in 1u32..=24,
            x in 0u32..=30,
            y in 0u32..=30,
            w in 1u32..=30,
            h in 1u32..=30,
            seed in any::<u64>(),
            n_strokes in 0usize..=3,
        ) {
            let mut data = Vec::with_capacity((iw * ih * 4) as usize);
            let mut state = seed ^ 0x2545_f491_4f6c_dd1d;
            for _ in 0..(iw * ih * 4) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                data.push(state as u8);
            }
            let source = RgbaImage::from_rgba(iw, ih, data).unwrap();
            let mut strokes = Vec::new();
            for si in 0..n_strokes {
                let n = 1 + (si * 3 + (seed as usize)) % 5;
                let mut points = Vec::new();
                for pi in 0..n {
                    let v = seed.wrapping_add((si * 31 + pi * 17) as u64);
                    points.push(pt(
                        ((v & 0xff) as f32) * 0.5 - 20.0,
                        (((v >> 8) & 0xff) as f32) * 0.5 - 20.0,
                    ));
                }
                strokes.push(stroke(
                    RgbColor { r: (seed & 0xff) as u8, g: 100, b: 200 },
                    [1.0, 2.5, 8.0][si % 3],
                    points,
                ));
            }
            let rect = RectI { x, y, w, h };
            match render_cropped(&source, rect, &strokes) {
                Ok(out) => {
                    let expected = normalize_crop(rect, iw, ih).unwrap();
                    prop_assert_eq!(out.width(), expected.w);
                    prop_assert_eq!(out.height(), expected.h);
                    prop_assert_eq!(out.data().len() as u64, expected.area() * 4);
                }
                Err(e) => {
                    prop_assert!(matches!(e, CoreError::InvalidCrop(_)));
                    prop_assert!(normalize_crop(rect, iw, ih).is_err());
                }
            }
        }

        #[test]
        fn extreme_valid_strokes_never_panic(
            seed in any::<u64>(),
            n_points in 1usize..=8,
            width_choice in 0usize..=5,
            crop_choice in 0usize..=3,
        ) {
            let source = solid(16, 16, [255, 255, 255, 255]);
            let crops = [
                RectI { x: 0, y: 0, w: 16, h: 16 },
                RectI { x: 5, y: 5, w: 8, h: 8 },
                RectI { x: 10, y: 10, w: 20, h: 20 },
                RectI { x: 3, y: 4, w: 1, h: 1 },
            ];
            let crop = crops[crop_choice];
            let widths = [0.01f32, 0.5, 1.0, 4.0, 256.0, 1024.0];
            let coords = [
                -1_000_000.0f32, -1_000.0, -50.0, -1.0, 0.0, 0.5, 8.0, 15.5, 16.0, 100.0,
                1_000.0, 1_000_000.0,
            ];
            let mut state = seed ^ 0xa076_1d64_78bd_642f;
            let mut next = || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let mut points = Vec::with_capacity(n_points);
            for _ in 0..n_points {
                let x = coords[(next() as usize) % coords.len()];
                let y = coords[(next() as usize) % coords.len()];
                let frac = (next() & 0xff) as f32 / 256.0;
                points.push(pt(
                    (x + frac).clamp(-1_000_000.0, 1_000_000.0),
                    (y - frac).clamp(-1_000_000.0, 1_000_000.0),
                ));
            }
            let s = stroke(
                RgbColor { r: 255, g: 0, b: 0 },
                widths[width_choice],
                points,
            );
            let out = render_cropped(&source, crop, &[s]).unwrap();
            let expected = normalize_crop(crop, 16, 16).unwrap();
            prop_assert_eq!(out.width(), expected.w);
            prop_assert_eq!(out.height(), expected.h);
        }
    }
}
