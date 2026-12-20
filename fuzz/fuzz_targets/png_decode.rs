#![no_main]

use libfuzzer_sys::fuzz_target;
use proxima_core::{
    decode_png, encode_png, normalize_crop, render_cropped, Document, Limits, RectI, RgbColor,
    RgbaImage, Stroke, StrokePoint,
};

const MAX_SIDE: u32 = 256;
const MAX_PIXELS: u64 = 256 * 256;
const MAX_PNG: usize = 128 * 1024;

fn bounded_limits() -> Limits {
    Limits {
        max_image_pixels: MAX_PIXELS,
        max_image_side: MAX_SIDE,
        max_png_bytes: MAX_PNG,
        max_strokes: 8,
        max_points_per_stroke: 16,
        max_total_points: 32,
        max_stroke_width: 32.0,
    }
}

fn bytes_at(data: &[u8], off: usize, n: usize) -> &[u8] {
    if off >= data.len() {
        return &[];
    }
    let end = off.saturating_add(n).min(data.len());
    &data[off..end]
}

fn derive_crop(data: &[u8], w: u32, h: u32) -> RectI {
    // Derive raw (possibly out-of-bounds) rectangles if available, otherwise a
    // small slice of the image; fall back to the full image on any error.
    if data.len() >= 16 {
        let u = |off: usize| {
            let b = bytes_at(data, off, 4);
            if b.len() == 4 {
                u32::from_le_bytes([b[0], b[1], b[2], b[3]])
            } else {
                0
            }
        };
        let raw = RectI {
            x: u(0),
            y: u(4),
            w: u(8),
            h: u(12),
        };
        normalize_crop(raw, w, h).unwrap_or_else(|_| RectI::full(w, h).unwrap())
    } else {
        RectI::full(w, h).unwrap()
    }
}

fn derive_stroke(chunk: &[u8], extreme: bool) -> Stroke {
    let b = |i: usize| chunk.get(i).copied().unwrap_or(0);
    let color = RgbColor {
        r: b(0),
        g: b(1),
        b: b(2),
    };
    // Mostly bounded, finite widths/points so drawing actually runs; every so
    // often pass raw f32 bit patterns to exercise validation of hostile values.
    if extreme && chunk.len() >= 12 {
        let width = f32::from_le_bytes([b(3), b(4), b(5), b(6)]);
        let x = f32::from_le_bytes([b(7), b(8), b(9), b(10)]);
        let y = f32::from_le_bytes([b(11), b(12), b(13), b(14)]);
        return Stroke {
            color,
            width,
            points: vec![StrokePoint { x, y }],
        };
    }
    let width = 1.0 + f32::from(b(3) % 32);
    let body = bytes_at(chunk, 4, chunk.len().saturating_sub(4));
    let mut points = Vec::new();
    for pair in body.chunks(4).take(12) {
        if points.len() >= 8 {
            break;
        }
        let x = i16::from_le_bytes([*pair.first().unwrap_or(&0), *pair.get(1).unwrap_or(&0)]);
        let y = i16::from_le_bytes([*pair.get(2).unwrap_or(&0), *pair.get(3).unwrap_or(&0)]);
        points.push(StrokePoint {
            x: f32::from(x) * 8.0,
            y: f32::from(y) * 8.0,
        });
    }
    if points.is_empty() {
        points.push(StrokePoint { x: 1.0, y: 1.0 });
    }
    Stroke {
        color,
        width,
        points,
    }
}

fuzz_target!(|data: &[u8]| {
    // Keep individual iterations small; the fuzzer still mutates the prefix
    // that drives PNG decoding.
    if data.len() > MAX_PNG {
        return;
    }
    let limits = bounded_limits();

    // 1. Decode arbitrary bytes under bounded limits.
    let Ok(image) = decode_png(data, &limits) else {
        return;
    };
    assert!(image.width() <= MAX_SIDE);
    assert!(image.height() <= MAX_SIDE);
    assert!(u64::from(image.width()) * u64::from(image.height()) <= MAX_PIXELS);
    assert_eq!(
        image.data().len(),
        image.width() as usize * image.height() as usize * 4
    );

    // 2. Re-encode and check the encode/decode roundtrip. Only re-decode when
    // the encoded output itself fits the bounded byte limit.
    let encoded = encode_png(&image).expect("re-encoding a decoded image must succeed");
    if encoded.len() <= limits.max_png_bytes {
        let round = decode_png(&encoded, &limits).expect("re-decoding our own PNG must succeed");
        assert_eq!(round, image, "RGBA8 encode/decode roundtrip changed pixels");
    } else {
        // Still make sure a larger limit accepts it.
        let hard = Limits::hard();
        let round = decode_png(&encoded, &hard).expect("decoding our own PNG under hard limits");
        assert_eq!(round, image);
    }

    // 3. Derived crop + strokes through render_cropped.
    let tail = bytes_at(data, 16, 96);
    let crop = derive_crop(tail, image.width(), image.height());
    let full = RectI::full(image.width(), image.height()).unwrap();
    let mut strokes = Vec::new();
    if !tail.is_empty() {
        let count = 1 + (tail[0] as usize % 3);
        let mut off = 1usize;
        for i in 0..count {
            let seg = bytes_at(tail, off, 20);
            if seg.is_empty() {
                break;
            }
            strokes.push(derive_stroke(seg, i == count - 1 && tail[0] & 0x80 != 0));
            off = off.saturating_add(20);
        }
    }
    for test_crop in [
        crop,
        full,
        RectI {
            x: u32::MAX,
            y: u32::MAX,
            w: u32::MAX,
            h: u32::MAX,
        },
    ] {
        match render_cropped(&image, test_crop, &strokes) {
            Ok(rendered) => {
                let expected = normalize_crop(test_crop, image.width(), image.height()).unwrap();
                assert_eq!(rendered.width(), expected.w);
                assert_eq!(rendered.height(), expected.h);
                assert_eq!(
                    rendered.data().len(),
                    rendered.width() as usize * rendered.height() as usize * 4
                );
            }
            Err(_) => {
                // Only out-of-intersection crops or invalid strokes may fail.
                let _ = normalize_crop(test_crop, image.width(), image.height());
            }
        }
    }

    // 4. Tiny Document operations with the same image and strokes.
    if let Ok(mut doc) = Document::new(image, limits) {
        let _ = doc.set_crop(crop);
        for s in &strokes {
            let _ = doc.add_stroke(s.clone());
        }
        let _ = doc.set_crop(RectI {
            x: u32::MAX,
            y: 0,
            w: 10,
            h: 10,
        });
        let _ = doc.undo();
        let _ = doc.redo();
        let png = doc
            .render_png()
            .expect("document render of valid state must succeed");
        // The rendered crop can be larger than the input byte budget, so use
        // hard limits for this roundtrip check.
        let decoded = decode_png(&png, &Limits::hard()).expect("document PNG must decode");
        assert_eq!(decoded.width(), doc.crop().w);
        assert_eq!(decoded.height(), doc.crop().h);
        // RgbaImage constructor sanity from raw bytes.
        let _ = RgbaImage::from_rgba(1, 1, bytes_at(data, 0, 4).to_vec());
    }
});
