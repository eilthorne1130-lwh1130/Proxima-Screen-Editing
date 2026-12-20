#![no_main]

use libfuzzer_sys::fuzz_target;
use proxima_core::{decode_png, Document, Limits, RectI, RgbColor, RgbaImage, Stroke, StrokePoint};
use proxima_screen_editing::protocol::{ClientMessage, RectSpec, StrokeSpec};
use serde_json::Value;

const SIDE: u32 = 8;

fn limits() -> Limits {
    Limits {
        max_image_pixels: u64::from(SIDE) * u64::from(SIDE),
        max_image_side: SIDE,
        max_png_bytes: 4096,
        max_strokes: 4,
        max_points_per_stroke: 12,
        max_total_points: 24,
        max_stroke_width: 16.0,
    }
}

fn new_doc() -> Document {
    let image = RgbaImage::new_blank(SIDE, SIDE).expect("blank image");
    Document::new(image, limits()).expect("small document")
}

fn apply_spec(doc: &mut Document, spec: &StrokeSpec) {
    let Ok(color) = RgbColor::parse_hex(&spec.color) else {
        return;
    };
    let points: Vec<StrokePoint> = spec
        .points
        .iter()
        .map(|p| StrokePoint { x: p.x, y: p.y })
        .collect();
    let _ = doc.add_stroke(Stroke {
        color,
        width: spec.width,
        points,
    });
}

fn apply_rect(doc: &mut Document, rect: RectSpec) {
    let _ = doc.set_crop(RectI {
        x: rect.x,
        y: rect.y,
        w: rect.w,
        h: rect.h,
    });
}

fn apply_value(doc: &mut Document, value: &Value) {
    // Accept a few JSON shapes resembling protocol messages and raw specs.
    match value {
        Value::Object(map) => {
            let kind = map.get("type").and_then(Value::as_str);
            match kind {
                Some("stroke") => {
                    if let Some(stroke) = map.get("stroke") {
                        if let Ok(spec) = serde_json::from_value::<StrokeSpec>(stroke.clone()) {
                            apply_spec(doc, &spec);
                        }
                    }
                }
                Some("set_crop") => {
                    if let Some(rect) = map.get("rect") {
                        if let Ok(spec) = serde_json::from_value::<RectSpec>(rect.clone()) {
                            apply_rect(doc, spec);
                        }
                    }
                }
                Some("undo") => {
                    doc.undo();
                }
                Some("redo") => {
                    doc.redo();
                }
                _ => {
                    if let Ok(spec) = serde_json::from_value::<StrokeSpec>(value.clone()) {
                        apply_spec(doc, &spec);
                    }
                    if let Ok(rect) = serde_json::from_value::<RectSpec>(value.clone()) {
                        apply_rect(doc, rect);
                    }
                }
            }
        }
        Value::Array(items) => {
            // Sequence of small operations: [selector, payload...].
            for item in items.iter().take(16) {
                let selector = item
                    .get("op")
                    .and_then(Value::as_u64)
                    .or_else(|| item.as_u64())
                    .unwrap_or(0);
                match selector % 5 {
                    0 => {
                        if let Ok(spec) = serde_json::from_value::<StrokeSpec>(item.clone()) {
                            apply_spec(doc, &spec);
                        }
                    }
                    1 => {
                        if let Ok(rect) = serde_json::from_value::<RectSpec>(item.clone()) {
                            apply_rect(doc, rect);
                        }
                    }
                    2 => {
                        doc.undo();
                    }
                    3 => {
                        doc.redo();
                    }
                    _ => {
                        let _ = doc.render();
                    }
                }
            }
        }
        _ => {}
    }
}

fn raw_stroke(chunk: &[u8]) -> Stroke {
    let b = |i: usize| chunk.get(i).copied().unwrap_or(0);
    let color = RgbColor {
        r: b(0),
        g: b(1),
        b: b(2),
    };
    // Mostly produce small, valid strokes so drawing and history paths run;
    // occasionally feed raw f32 bit patterns (NaN/Inf/huge) to validation.
    let extreme = b(3) % 16 == 15;
    let width = if extreme {
        f32::from_le_bytes([b(4), b(5), b(6), b(7)])
    } else {
        0.5 + f32::from(b(3) % 16)
    };
    let mut points = Vec::new();
    let rest = if extreme {
        &chunk[5.min(chunk.len())..]
    } else {
        &chunk[4.min(chunk.len())..]
    };
    if extreme {
        for pair in rest.chunks(8).take(8) {
            let mut xb = [0u8; 4];
            let mut yb = [0u8; 4];
            for (i, v) in pair.iter().take(4).enumerate() {
                xb[i] = *v;
            }
            for (i, v) in pair.iter().skip(4).take(4).enumerate() {
                yb[i] = *v;
            }
            points.push(StrokePoint {
                x: f32::from_le_bytes(xb),
                y: f32::from_le_bytes(yb),
            });
        }
    } else {
        for pair in rest.chunks(2).take(8) {
            let x = pair[0] as i8 as f32 * 8.0;
            let y = pair.get(1).copied().unwrap_or(0) as i8 as f32 * 8.0;
            points.push(StrokePoint { x, y });
        }
    }
    if points.is_empty() {
        points.push(StrokePoint { x: 0.0, y: 0.0 });
    }
    Stroke {
        color,
        width,
        points,
    }
}

fn apply_raw(doc: &mut Document, data: &[u8]) {
    // Drive document operations directly from arbitrary bytes so that even
    // non-JSON input still exercises add_stroke/set_crop/undo/redo.
    for (index, chunk) in data.chunks(24).take(24).enumerate() {
        let selector = chunk[0] % 5;
        match selector {
            0 => {
                let _ = doc.add_stroke(raw_stroke(chunk));
            }
            1 => {
                let g = |i: usize, default: u8| chunk.get(i).copied().unwrap_or(default);
                let rect = RectI {
                    x: u32::from(g(1, 0)) * 3,
                    y: u32::from(g(2, 0)) * 3,
                    w: 1 + u32::from(g(3, 0)) % 12,
                    h: 1 + u32::from(g(4, 0)) % 12,
                };
                let _ = doc.set_crop(rect);
            }
            2 => {
                doc.undo();
            }
            3 => {
                doc.redo();
            }
            _ => {
                let _ = doc.render();
            }
        }
        // Occasionally use a deliberately absurd rectangle.
        if index == 0 && chunk.len() > 6 && chunk[5] == 0xff {
            let _ = doc.set_crop(RectI {
                x: u32::MAX - 1,
                y: u32::MAX,
                w: u32::MAX,
                h: u32::MAX,
            });
        }
    }
}

fn check_invariants(doc: &Document) {
    let crop = doc.crop();
    assert!(crop.w > 0 && crop.h > 0);
    assert!(u64::from(crop.x) + u64::from(crop.w) <= u64::from(SIDE));
    assert!(u64::from(crop.y) + u64::from(crop.h) <= u64::from(SIDE));
    let strokes = doc.strokes();
    assert_eq!(strokes.len(), doc.stroke_count());
    assert!(strokes.len() <= 4);
    let pts: usize = strokes.iter().map(|s| s.points.len()).sum();
    assert_eq!(pts, doc.total_points());
    assert!(pts <= 24);
}

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }
    let mut doc = new_doc();

    if let Ok(text) = std::str::from_utf8(data) {
        if let Ok(value) = serde_json::from_str::<Value>(text) {
            apply_value(&mut doc, &value);
        }
        if let Ok(spec) = serde_json::from_str::<StrokeSpec>(text) {
            apply_spec(&mut doc, &spec);
        }
        if let Ok(rect) = serde_json::from_str::<RectSpec>(text) {
            apply_rect(&mut doc, rect);
        }
        if let Ok(msg) = serde_json::from_str::<ClientMessage>(text) {
            match msg {
                ClientMessage::Stroke { stroke, .. } => apply_spec(&mut doc, &stroke),
                ClientMessage::SetCrop { rect, .. } => apply_rect(&mut doc, rect),
                ClientMessage::Undo { .. } => {
                    doc.undo();
                }
                ClientMessage::Redo { .. } => {
                    doc.redo();
                }
                _ => {}
            }
        }
    }

    apply_raw(&mut doc, data);
    check_invariants(&doc);

    let png = doc.render_png().expect("render_png of valid document");
    let decoded = decode_png(&png, &Limits::hard()).expect("render_png output must decode");
    assert_eq!(decoded.width(), doc.crop().w);
    assert_eq!(decoded.height(), doc.crop().h);

    // Undo everything then redo everything; state must stay consistent.
    let undo_steps = doc.stroke_count() + 10;
    for _ in 0..undo_steps {
        if !doc.undo() {
            break;
        }
    }
    check_invariants(&doc);
    let _ = doc.render();
    for _ in 0..(undo_steps + 10) {
        if !doc.redo() {
            break;
        }
    }
    check_invariants(&doc);
});
