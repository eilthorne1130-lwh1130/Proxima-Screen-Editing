//! Adversarial/extreme-environment tests for the pure editing core.
//!
//! These are hermetic: no filesystem, network, desktop or clipboard access.

use std::time::Instant;

use proxima_core::{
    compute_display, decode_png, encode_png, normalize_crop, render_cropped, Document, Limits,
    RectI, RgbColor, RgbaImage, Stroke, StrokePoint, HARD_MAX_IMAGE_PIXELS, HARD_MAX_IMAGE_SIDE,
    HARD_MAX_PNG_BYTES,
};

const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

fn ihdr(width: u32, height: u32, depth: u8, color: u8, interlace: u8) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&SIG);
    let mut data = Vec::with_capacity(13);
    data.extend_from_slice(&width.to_be_bytes());
    data.extend_from_slice(&height.to_be_bytes());
    data.extend_from_slice(&[depth, color, 0, 0, interlace]);
    out.extend_from_slice(&13u32.to_be_bytes());
    out.extend_from_slice(b"IHDR");
    out.extend_from_slice(&data);
    out.extend_from_slice(&[0, 0, 0, 0]); // CRC not checked by header precheck
    out
}

fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&(data.len() as u32).to_be_bytes());
    v.extend_from_slice(kind);
    v.extend_from_slice(data);
    v.extend_from_slice(&[0, 0, 0, 0]);
    v
}

fn push_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Build a syntactically valid PNG header + IEND with an optional IDAT payload.
fn handcrafted_png(width: u32, height: u32, idat: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&SIG);
    let mut hdr = Vec::new();
    hdr.extend_from_slice(&width.to_be_bytes());
    hdr.extend_from_slice(&height.to_be_bytes());
    hdr.extend_from_slice(&[8, 6, 0, 0, 0]); // RGBA8, no interlace
    let mut ihdr_chunk = chunk(b"IHDR", &hdr);
    let crc = push_crc32(&ihdr_chunk[4..]);
    let n = ihdr_chunk.len();
    ihdr_chunk[n - 4..].copy_from_slice(&crc.to_be_bytes());
    out.extend_from_slice(&ihdr_chunk);
    if !idat.is_empty() {
        let mut idat_chunk = chunk(b"IDAT", idat);
        let crc = push_crc32(&idat_chunk[4..]);
        let n = idat_chunk.len();
        idat_chunk[n - 4..].copy_from_slice(&crc.to_be_bytes());
        out.extend_from_slice(&idat_chunk);
    }
    let mut iend = chunk(b"IEND", &[]);
    let crc = push_crc32(&iend[4..]);
    let n = iend.len();
    iend[n - 4..].copy_from_slice(&crc.to_be_bytes());
    out.extend_from_slice(&iend);
    out
}

fn sample_image(w: u32, h: u32) -> RgbaImage {
    let mut data = vec![0u8; (w * h * 4) as usize];
    for (i, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        px[0] = (i % 251) as u8;
        px[1] = ((i / 7) % 253) as u8;
        px[2] = ((i / 13) % 241) as u8;
        px[3] = 200;
    }
    RgbaImage::from_rgba(w, h, data).unwrap()
}

#[test]
fn png_header_declarations_are_rejected_before_allocation() {
    let limits = Limits::default();

    // Empty / garbage / truncated headers.
    for input in [
        &b""[..],
        b"not a png",
        &SIG[..],
        &SIG[..8]
            .iter()
            .copied()
            .chain([0, 0, 0, 13, b'I', b'H', b'D', b'R'])
            .collect::<Vec<_>>()[..],
    ] {
        assert!(decode_png(input, &limits).is_err(), "accepted {input:?}");
    }

    // Hostile dimensions: zero, max u32, huge side, huge pixel count, and
    // dimension products that overflow u32/u64 when multiplied.
    for (w, h) in [
        (0u32, 1u32),
        (1, 0),
        (u32::MAX, u32::MAX),
        (16_384, 16_384),
        (32_768, 32_768),
        (100_000, 1),
        (1, 100_000),
        (16_385, 1),
        (1, 16_385),
    ] {
        let png = ihdr(w, h, 8, 6, 0);
        let err = decode_png(&png, &limits).expect_err("hostile size accepted");
        assert!(
            matches!(err.code(), "limits_exceeded" | "invalid_png"),
            "unexpected error for {w}x{h}: {err:?}"
        );
    }

    // Unsupported color/depth/interlace combinations.
    for (depth, color, interlace) in [
        (8u8, 6u8, 2u8),
        (0, 6, 0),
        (3, 6, 0),
        (8, 1, 0),
        (8, 5, 0),
        (8, 7, 0),
        (16, 3, 0),
        (8, 6, 1), // Adam7 is legal but rejected by our precheck only if >1; 1 is allowed
    ] {
        let png = ihdr(8, 8, depth, color, interlace);
        let res = decode_png(&png, &limits);
        if (depth, color, interlace) == (8, 6, 1) {
            // Interlace 1 is syntactically supported; the truncated body must
            // still fail without panicking.
            assert!(res.is_err());
        } else {
            assert!(
                res.is_err(),
                "accepted unsupported format {depth}/{color}/{interlace}"
            );
        }
    }

    // IHDR with wrong chunk length or name.
    let mut bad = ihdr(8, 8, 8, 6, 0);
    bad[8..12].copy_from_slice(&12u32.to_be_bytes());
    assert!(decode_png(&bad, &limits).is_err());
    let mut bad = ihdr(8, 8, 8, 6, 0);
    bad[12..16].copy_from_slice(b"IDAT");
    assert!(decode_png(&bad, &limits).is_err());
}

#[test]
fn truncated_and_mutated_pngs_never_panic() {
    let image = sample_image(5, 3);
    let valid = encode_png(&image).unwrap();
    let limits = Limits::default();

    // Every proper prefix of a valid PNG must be rejected. `finish()` consumes
    // through IEND, so a truncated file cannot silently pass.
    for cut in 0..valid.len() {
        let res = decode_png(&valid[..cut], &limits);
        assert!(
            res.is_err(),
            "truncated PNG prefix {cut}/{} was accepted",
            valid.len()
        );
    }
    assert_eq!(decode_png(&valid, &limits).unwrap(), image);

    // Single-byte corruptions must return a Result (never panic), and any
    // successful decode must still produce a consistent image.
    for i in 0..valid.len() {
        for xor in [0x01u8, 0x80, 0xff] {
            let mut mutated = valid.clone();
            mutated[i] ^= xor;
            if let Ok(img) = decode_png(&mutated, &limits) {
                assert!(img.width() > 0 && img.height() > 0);
                assert_eq!(img.data().len(), (img.width() * img.height() * 4) as usize);
            }
        }
    }
}

#[test]
fn compression_bomb_is_bounded_by_limits() {
    // 2048x2048 solid image: 16 MiB decoded RGBA but a tiny compressed PNG.
    let image = RgbaImage::new_blank(2048, 2048).unwrap();
    let bomb = encode_png(&image).unwrap();
    assert!(
        bomb.len() < 100 * 1024,
        "expected a small compressed bomb, got {} bytes",
        bomb.len()
    );

    // 1. Byte cap rejects it first.
    let byte_cap = Limits {
        max_png_bytes: bomb.len() - 1,
        ..Limits::default()
    };
    assert_eq!(
        decode_png(&bomb, &byte_cap).unwrap_err().code(),
        "limits_exceeded"
    );

    // 2. Side cap rejects the 2048 width even though the file is small.
    let side_cap = Limits {
        max_image_side: 2047,
        ..Limits::default()
    };
    assert_eq!(
        decode_png(&bomb, &side_cap).unwrap_err().code(),
        "limits_exceeded"
    );

    // 3. Pixel cap rejects one pixel short of the declaration.
    let pixel_cap = Limits {
        max_image_pixels: 2048 * 2048 - 1,
        ..Limits::default()
    };
    assert_eq!(
        decode_png(&bomb, &pixel_cap).unwrap_err().code(),
        "limits_exceeded"
    );

    // 4. Within limits the same bytes decode to the declared pixel count.
    let ok = decode_png(&bomb, &Limits::default()).expect("bomb should decode within limits");
    assert_eq!((ok.width(), ok.height()), (2048, 2048));
    assert_eq!(ok.data().len(), 2048 * 2048 * 4);
    assert!(ok.data().iter().all(|&b| b == 0));

    // 5. Handcrafted 16384x16384 stream with a garbage payload is rejected by
    //    the header guard before decompression begins.
    let huge = handcrafted_png(16_384, 16_384, &[0x78, 0x9c, 0x03, 0x00]);
    let err = decode_png(&huge, &Limits::hard()).unwrap_err();
    assert_eq!(err.code(), "limits_exceeded");

    // 6. Declared size fits but the central directory/IDAT stream is malformed.
    let malformed = handcrafted_png(1, 1, &[0xff, 0xff, 0xff, 0xff]);
    assert!(decode_png(&malformed, &Limits::default()).is_err());
}

#[test]
fn tiny_limits_and_clamping_hold() {
    let tiny = Limits {
        max_image_pixels: 1,
        max_image_side: 1,
        max_png_bytes: 1024,
        max_strokes: 1,
        max_points_per_stroke: 1,
        max_total_points: 1,
        max_stroke_width: 1.0,
    }
    .clamped();
    let img = RgbaImage::new_blank(2, 1).unwrap();
    let png = encode_png(&img).unwrap();
    assert_eq!(
        decode_png(&png, &tiny).unwrap_err().code(),
        "limits_exceeded"
    );
    assert!(Document::new(img, tiny).is_err());

    let one = RgbaImage::new_blank(1, 1).unwrap();
    let one_png = encode_png(&one).unwrap();
    assert!(decode_png(&one_png, &tiny).is_ok());

    // Hard ceilings cannot be raised by unclamped limits.
    let absurd = Limits {
        max_png_bytes: usize::MAX,
        max_image_pixels: u64::MAX,
        max_image_side: u32::MAX,
        max_strokes: usize::MAX,
        max_points_per_stroke: usize::MAX,
        max_total_points: usize::MAX,
        max_stroke_width: f32::INFINITY,
    };
    let c = absurd.clamped();
    assert_eq!(c.max_png_bytes, HARD_MAX_PNG_BYTES);
    assert_eq!(c.max_image_pixels, HARD_MAX_IMAGE_PIXELS);
    assert_eq!(c.max_image_side, HARD_MAX_IMAGE_SIDE);
    assert!(c.max_stroke_width.is_finite() && c.max_stroke_width > 0.0);
    // Passing unclamped limits directly into decode_png must still respect the
    // hard caps (a declared 100_000x100_000 image cannot slip through).
    let huge = ihdr(100_000, 100_000, 8, 6, 0);
    assert_eq!(
        decode_png(&huge, &absurd).unwrap_err().code(),
        "limits_exceeded"
    );

    // RgbaImage arithmetic overflow is rejected.
    let err = RgbaImage::from_rgba(u32::MAX, u32::MAX, Vec::new()).unwrap_err();
    assert_eq!(err.code(), "invalid_image");
    let err = RgbaImage::new_blank(u32::MAX, u32::MAX).unwrap_err();
    assert_eq!(err.code(), "invalid_image");
    assert!(RgbaImage::from_rgba(0, 5, Vec::new()).is_err());
    assert!(RgbaImage::from_rgba(2, 2, vec![0; 15]).is_err());
}

#[test]
fn hostile_strokes_crops_and_display_math() {
    let image = sample_image(16, 12);
    let limits = Limits {
        max_strokes: 2,
        max_points_per_stroke: 3,
        max_total_points: 4,
        max_stroke_width: 8.0,
        ..Limits::default()
    };
    let mut doc = Document::new(image.clone(), limits).unwrap();
    let red = RgbColor { r: 255, g: 0, b: 0 };

    // Bad hex strings.
    for bad in [
        "",
        "#",
        "#fff",
        "#gggggg",
        "#12345",
        "#1234567",
        "123456",
        "#+12345",
        "#12 456",
        "#１２３４５６",
        "#\u{0}12345",
    ] {
        assert!(RgbColor::parse_hex(bad).is_err(), "accepted color {bad:?}");
    }
    assert_eq!(RgbColor::parse_hex("#aBcDeF").unwrap().to_hex(), "#abcdef");

    // Malformed strokes are rejected and leave document state untouched.
    let bad_strokes = vec![
        Stroke {
            color: red,
            width: 0.0,
            points: vec![StrokePoint { x: 0.0, y: 0.0 }],
        },
        Stroke {
            color: red,
            width: -0.0,
            points: vec![StrokePoint { x: 0.0, y: 0.0 }],
        },
        Stroke {
            color: red,
            width: -1.0,
            points: vec![StrokePoint { x: 0.0, y: 0.0 }],
        },
        Stroke {
            color: red,
            width: f32::NAN,
            points: vec![StrokePoint { x: 0.0, y: 0.0 }],
        },
        Stroke {
            color: red,
            width: f32::INFINITY,
            points: vec![StrokePoint { x: 0.0, y: 0.0 }],
        },
        Stroke {
            color: red,
            width: 8.01,
            points: vec![StrokePoint { x: 0.0, y: 0.0 }],
        },
        Stroke {
            color: red,
            width: 8.0,
            points: vec![],
        },
        Stroke {
            color: red,
            width: 2.0,
            points: vec![StrokePoint {
                x: f32::NAN,
                y: 0.0,
            }],
        },
        Stroke {
            color: red,
            width: 2.0,
            points: vec![StrokePoint {
                x: f32::INFINITY,
                y: 0.0,
            }],
        },
        Stroke {
            color: red,
            width: 2.0,
            points: vec![StrokePoint {
                x: 1_000_000.1,
                y: 0.0,
            }],
        },
        Stroke {
            color: red,
            width: 2.0,
            points: vec![StrokePoint {
                x: 0.0,
                y: -1_000_000.1,
            }],
        },
        Stroke {
            color: red,
            width: 2.0,
            points: vec![StrokePoint { x: 0.0, y: 0.0 }; 4],
        },
    ];
    for (i, s) in bad_strokes.iter().enumerate() {
        assert!(
            doc.add_stroke(s.clone()).is_err(),
            "bad stroke #{i} accepted"
        );
        assert_eq!(doc.stroke_count(), 0);
        assert!(!doc.can_undo());
    }
    // Direct render/validate paths reject strokes that violate the hard limits
    // (document-only limits such as max_stroke_width=8 are naturally laxer).
    for s in &bad_strokes {
        let res = render_cropped(
            &image,
            RectI::full(16, 12).unwrap(),
            std::slice::from_ref(s),
        );
        if s.validate(&Limits::hard()).is_err() {
            assert!(res.is_err(), "hard-invalid stroke rendered: {s:?}");
        }
    }

    // Valid strokes are accepted until each limit triggers.
    let ok_stroke = |n: usize| Stroke {
        color: red,
        width: 2.0,
        points: vec![StrokePoint { x: 1.0, y: 1.0 }; n],
    };
    doc.add_stroke(ok_stroke(3)).expect("3-point stroke");
    doc.add_stroke(ok_stroke(1)).expect("1-point stroke");
    // Third stroke exceeds max_strokes.
    assert_eq!(
        doc.add_stroke(ok_stroke(1)).unwrap_err().code(),
        "limits_exceeded"
    );
    // Aggregate point cap: undo one, then adding 4 points exceeds max_total.
    doc.undo();
    let err = doc.add_stroke(ok_stroke(4)).unwrap_err();
    assert_eq!(err.code(), "limits_exceeded");
    assert!(doc.redo());
    assert_eq!(doc.total_points(), 4);

    // Huge crops are normalized or rejected without overflow.
    for rect in [
        RectI {
            x: u32::MAX,
            y: u32::MAX,
            w: u32::MAX,
            h: u32::MAX,
        },
        RectI {
            x: 16,
            y: 0,
            w: 1,
            h: 1,
        },
        RectI {
            x: 0,
            y: 12,
            w: 5,
            h: 1,
        },
        RectI {
            x: 0,
            y: 0,
            w: 0,
            h: 5,
        },
        RectI {
            x: 0,
            y: 0,
            w: 5,
            h: 0,
        },
        RectI {
            x: 16,
            y: 0,
            w: 0,
            h: 0,
        },
    ] {
        assert!(doc.set_crop(rect).is_err(), "accepted crop {rect:?}");
        assert!(
            render_cropped(&image, rect, &[]).is_err(),
            "rendered crop {rect:?}"
        );
    }
    // Overflowing right/bottom edges clamp to the image, not wrap.
    assert_eq!(
        normalize_crop(
            RectI {
                x: 15,
                y: 11,
                w: u32::MAX,
                h: u32::MAX
            },
            16,
            12
        )
        .unwrap(),
        RectI {
            x: 15,
            y: 11,
            w: 1,
            h: 1
        }
    );
    assert_eq!(
        normalize_crop(
            RectI {
                x: 0,
                y: 0,
                w: u32::MAX,
                h: u32::MAX
            },
            16,
            12
        )
        .unwrap(),
        RectI {
            x: 0,
            y: 0,
            w: 16,
            h: 12
        }
    );
    // Out-of-range coordinates in render_cropped are rejected.
    assert_eq!(
        render_cropped(
            &image,
            RectI {
                x: u32::MAX,
                y: u32::MAX,
                w: u32::MAX,
                h: u32::MAX
            },
            &[]
        )
        .unwrap_err()
        .code(),
        "invalid_crop"
    );

    // Non-finite display math.
    for (lw, lh, scale) in [
        (f64::NAN, 1080.0, 1.0),
        (1920.0, f64::INFINITY, 1.0),
        (1920.0, 1080.0, 0.0),
        (1920.0, 1080.0, -1.0),
        (f64::MAX, f64::MAX, f64::MIN_POSITIVE),
    ] {
        assert!(compute_display(1920, 1080, lw, lh, scale).is_none());
    }
    assert!(compute_display(0, 1080, 1920.0, 1080.0, 1.0).is_none());
    let layout = compute_display(3840, 2160, 1920.0, 1080.0, 2.0).expect("4K on 1080p@2x");
    assert!(layout.logical_to_image(f64::NAN, 0.0).is_none());
    assert!(layout.image_to_logical(f64::INFINITY, 0.0).is_none());
    assert!(layout.logical_to_image(1e308, 1e308).is_none() || layout.image_per_logical == 0.0);
}

#[test]
fn synthetic_1080p_roundtrip_with_peak_rss_report() {
    run_synthetic_roundtrip(1920, 1080, "1080p");
}

#[test]
fn synthetic_4k_roundtrip_with_peak_rss_report() {
    run_synthetic_roundtrip(3840, 2160, "4K");
}

fn peak_rss_kb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        line.strip_prefix("VmHWM:")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|n| n.parse::<u64>().ok())
    })
}

fn run_synthetic_roundtrip(w: u32, h: u32, label: &str) {
    let start = Instant::now();
    // Solid image with a few sparse rows: compresses quickly while still
    // forcing real encode/decode/render work at full resolution.
    let mut data = vec![0x11u8; (w * h * 4) as usize];
    for y in (0..h).step_by(97) {
        let row = &mut data[(y * w * 4) as usize..((y + 1) * w * 4) as usize];
        for chunk in row.as_chunks_mut::<4>().0 {
            chunk.copy_from_slice(&[0x22, 0x33, 0x44, 0xff]);
        }
    }
    let image = RgbaImage::from_rgba(w, h, data).unwrap();

    let limits = Limits::default();
    let png = encode_png(&image).expect("encode full-resolution PNG");
    let decoded = decode_png(&png, &limits).expect("decode full-resolution PNG");
    assert_eq!(decoded, image);

    let crop = RectI {
        x: 0,
        y: 0,
        w: w / 2,
        h: h / 2,
    };
    let stroke = Stroke {
        color: RgbColor {
            r: 0,
            g: 255,
            b: 128,
        },
        width: 8.0,
        points: vec![
            StrokePoint { x: 10.0, y: 10.0 },
            StrokePoint {
                x: w as f32 / 2.0,
                y: h as f32 / 2.0,
            },
        ],
    };
    let rendered = render_cropped(&image, crop, std::slice::from_ref(&stroke))
        .expect("render half-resolution crop with stroke");
    assert_eq!((rendered.width(), rendered.height()), (w / 2, h / 2));
    let rendered_png = encode_png(&rendered).expect("encode rendered crop");
    let rendered_round = decode_png(&rendered_png, &limits).expect("decode rendered crop");
    assert_eq!(rendered_round, rendered);

    let elapsed = start.elapsed();
    let rss = peak_rss_kb().unwrap_or(0);
    // Report to stderr for evidence collection; visible with --nocapture.
    eprintln!(
        "RESOURCE {label} {w}x{h}: png={} bytes, crop_png={} bytes, elapsed={:.2}s, VmHWM={} KiB ({:.1} MiB)",
        png.len(),
        rendered_png.len(),
        elapsed.as_secs_f64(),
        rss,
        rss as f64 / 1024.0
    );
    // The decoded RGBA buffer alone is w*h*4 bytes; peak RSS must stay within a
    // generous multiple of the working set (no runaway amplification).
    let pixels_mb = (u64::from(w) * u64::from(h) * 4) / (1024 * 1024);
    assert!(
        rss >= pixels_mb,
        "VmHWM ({rss} KiB) below one image ({pixels_mb} MiB)"
    );
    assert!(
        rss < pixels_mb * 12 + 128 * 1024,
        "unexpected RSS {rss} KiB for {pixels_mb} MiB image"
    );
    assert!(
        elapsed.as_secs_f64() < 60.0,
        "roundtrip took too long: {elapsed:?}"
    );
}
