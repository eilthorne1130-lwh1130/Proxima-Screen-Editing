//! PNG decoding/encoding with dimension and allocation guards.

use crate::limits::{HARD_MAX_IMAGE_PIXELS, HARD_MAX_IMAGE_SIDE, HARD_MAX_PNG_BYTES};
use crate::{CoreError, Limits, RgbaImage};
use std::io::Cursor;

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const PNG_HEADER_MIN_LEN: usize = 8 + 4 + 4 + 13 + 4;

/// Decode a PNG into non-premultiplied RGBA8. Rejects non-PNG input, dimensions
/// above limits, oversized compressed input, and decompression bombs before
/// allocating the pixel buffer.
pub fn decode_png(bytes: &[u8], limits: &Limits) -> Result<RgbaImage, CoreError> {
    let max_bytes = limits.max_png_bytes.min(HARD_MAX_PNG_BYTES);
    if bytes.len() > max_bytes {
        return Err(CoreError::LimitsExceeded(format!(
            "PNG 数据大小 {} 字节超过上限 {max_bytes} 字节",
            bytes.len()
        )));
    }
    let max_pixels = limits.max_image_pixels.min(HARD_MAX_IMAGE_PIXELS);
    let max_side = limits.max_image_side.min(HARD_MAX_IMAGE_SIDE);

    // Parse signature and IHDR ourselves first so that hostile dimensions are
    // rejected before the decoder or our pixel buffer allocates anything.
    let (width, height) = parse_png_header(bytes, max_pixels, max_side)?;

    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| CoreError::LimitsExceeded("PNG 像素数溢出".to_owned()))?;
    let out_len_u64 = pixels
        .checked_mul(4)
        .ok_or_else(|| CoreError::LimitsExceeded("PNG 输出缓冲区大小溢出".to_owned()))?;
    let out_len = usize::try_from(out_len_u64)
        .map_err(|_| CoreError::LimitsExceeded("PNG 输出缓冲区过大".to_owned()))?;

    // The decoder's own budget covers one input-sized chunk buffer plus a few
    // scanlines of scratch space. All allocations derived from untrusted sizes
    // remain bounded by the already-checked input and dimension limits.
    let row_budget =
        usize::try_from(u64::from(width).saturating_mul(8).saturating_add(1)).unwrap_or(usize::MAX);
    let decoder_budget = max_bytes
        .saturating_add(row_budget.saturating_mul(8))
        .saturating_add(1024 * 1024);
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: decoder_budget,
        },
    );
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);

    let mut reader = decoder.read_info().map_err(map_decode_error)?;
    let (info_width, info_height) = reader.info().size();
    if info_width != width || info_height != height {
        return Err(CoreError::InvalidPng("PNG 头部尺寸不一致".to_owned()));
    }

    let (out_color, out_depth) = reader.output_color_type();
    if out_depth != png::BitDepth::Eight {
        return Err(CoreError::InvalidPng("不支持的 PNG 输出位深".to_owned()));
    }
    let samples = out_color.samples();
    if !matches!(
        out_color,
        png::ColorType::Rgb
            | png::ColorType::Rgba
            | png::ColorType::Grayscale
            | png::ColorType::GrayscaleAlpha
    ) {
        return Err(CoreError::InvalidPng("不支持的 PNG 颜色类型".to_owned()));
    }

    let expected_raw = usize::try_from(
        pixels
            .checked_mul(samples as u64)
            .ok_or_else(|| CoreError::LimitsExceeded("PNG 解码缓冲区大小溢出".to_owned()))?,
    )
    .map_err(|_| CoreError::LimitsExceeded("PNG 解码缓冲区过大".to_owned()))?;
    let raw_len = reader.output_buffer_size();
    if raw_len != expected_raw {
        return Err(CoreError::InvalidPng("PNG 解码缓冲区大小异常".to_owned()));
    }

    let mut raw = vec![0u8; raw_len];
    let frame = reader.next_frame(&mut raw).map_err(map_decode_error)?;
    // Consume the remaining chunks through IEND so that truncated files are
    // rejected rather than silently accepted after the last IDAT row.
    reader.finish().map_err(map_decode_error)?;
    if frame.width != width || frame.height != height || frame.bit_depth != png::BitDepth::Eight {
        return Err(CoreError::InvalidPng("PNG 帧尺寸或位深不受支持".to_owned()));
    }
    if frame.color_type != out_color || frame.buffer_size() != raw_len {
        return Err(CoreError::InvalidPng("PNG 帧格式不一致".to_owned()));
    }

    match frame.color_type {
        png::ColorType::Rgba => {
            // PNG stores straight (non-premultiplied) alpha and the decoder
            // already produced RGBA8, so the buffer is our final pixel data.
            if raw.len() != out_len {
                return Err(CoreError::InvalidPng("PNG 像素缓冲区大小异常".to_owned()));
            }
            RgbaImage::from_rgba(width, height, raw)
        }
        png::ColorType::Rgb => {
            let mut rgba = Vec::with_capacity(out_len);
            for px in raw.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 0xff]);
            }
            RgbaImage::from_rgba(width, height, rgba)
        }
        png::ColorType::Grayscale => {
            let mut rgba = Vec::with_capacity(out_len);
            for &gray in &raw {
                rgba.extend_from_slice(&[gray, gray, gray, 0xff]);
            }
            RgbaImage::from_rgba(width, height, rgba)
        }
        png::ColorType::GrayscaleAlpha => {
            let mut rgba = Vec::with_capacity(out_len);
            for px in raw.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            RgbaImage::from_rgba(width, height, rgba)
        }
        png::ColorType::Indexed => Err(CoreError::InvalidPng("不支持的 PNG 颜色类型".to_owned())),
    }
}

fn map_decode_error(err: png::DecodingError) -> CoreError {
    match err {
        png::DecodingError::LimitsExceeded => {
            CoreError::LimitsExceeded("PNG 解码超出资源上限".to_owned())
        }
        other => CoreError::InvalidPng(format!("PNG 解码失败：{other}")),
    }
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
    let b = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// Validate the PNG signature and IHDR chunk before any pixel allocation.
/// Returns `(width, height)` after enforcing limits and supported formats.
fn parse_png_header(bytes: &[u8], max_pixels: u64, max_side: u32) -> Result<(u32, u32), CoreError> {
    if bytes.len() < PNG_HEADER_MIN_LEN {
        return Err(CoreError::InvalidPng(
            "PNG 数据过短或缺少 IHDR 头".to_owned(),
        ));
    }
    if bytes.get(..8) != Some(&PNG_SIGNATURE[..]) {
        return Err(CoreError::InvalidPng("无效的 PNG 文件签名".to_owned()));
    }
    let chunk_len =
        read_u32_be(bytes, 8).ok_or_else(|| CoreError::InvalidPng("PNG 头部不完整".to_owned()))?;
    if bytes.get(12..16) != Some(&b"IHDR"[..]) || chunk_len != 13 {
        return Err(CoreError::InvalidPng(
            "PNG 首个数据块不是有效的 IHDR".to_owned(),
        ));
    }
    let width =
        read_u32_be(bytes, 16).ok_or_else(|| CoreError::InvalidPng("PNG 宽度缺失".to_owned()))?;
    let height =
        read_u32_be(bytes, 20).ok_or_else(|| CoreError::InvalidPng("PNG 高度缺失".to_owned()))?;
    let bit_depth = bytes[24];
    let color_type = bytes[25];
    let compression = bytes[26];
    let filter = bytes[27];
    let interlace = bytes[28];

    if width == 0 || height == 0 {
        return Err(CoreError::InvalidPng("PNG 图像尺寸不能为 0".to_owned()));
    }
    if compression != 0 || filter != 0 || interlace > 1 {
        return Err(CoreError::InvalidPng(
            "不支持的 PNG 压缩、过滤或交错方式".to_owned(),
        ));
    }
    if !is_supported_color_depth(color_type, bit_depth) {
        return Err(CoreError::InvalidPng(format!(
            "不支持的 PNG 颜色类型 {color_type} 或位深 {bit_depth}"
        )));
    }
    if width > max_side || height > max_side {
        return Err(CoreError::LimitsExceeded(format!(
            "PNG 尺寸 {width}×{height} 超过单边上限 {max_side} 像素"
        )));
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > max_pixels {
        return Err(CoreError::LimitsExceeded(format!(
            "PNG 像素数 {pixels} 超过上限 {max_pixels}"
        )));
    }
    Ok((width, height))
}

fn is_supported_color_depth(color_type: u8, bit_depth: u8) -> bool {
    matches!(
        (color_type, bit_depth),
        (0, 1 | 2 | 4 | 8 | 16) | (2, 8 | 16) | (3, 1 | 2 | 4 | 8) | (4, 8 | 16) | (6, 8 | 16)
    )
}

/// Encode RGBA8 as PNG with no ancillary metadata. Compression and filtering
/// are fixed so that the output is deterministic for identical pixels.
pub fn encode_png(image: &RgbaImage) -> Result<Vec<u8>, CoreError> {
    let width = image.width();
    let height = image.height();
    if width == 0 || height == 0 {
        return Err(CoreError::Encode("图像尺寸不能为 0".to_owned()));
    }
    let pixels = u64::from(width) * u64::from(height);
    if width > HARD_MAX_IMAGE_SIDE || height > HARD_MAX_IMAGE_SIDE || pixels > HARD_MAX_IMAGE_PIXELS
    {
        return Err(CoreError::LimitsExceeded(format!(
            "图像尺寸 {width}×{height} 超过编码上限"
        )));
    }
    let expected = pixels
        .checked_mul(4)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| CoreError::Encode("图像缓冲区大小溢出".to_owned()))?;
    if image.data().len() != expected {
        return Err(CoreError::Encode(format!(
            "图像缓冲区长度不匹配：期望 {expected} 字节，实际 {}",
            image.data().len()
        )));
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Default);
        encoder.set_filter(png::FilterType::Sub);
        encoder.set_adaptive_filter(png::AdaptiveFilterType::NonAdaptive);
        let mut writer = encoder
            .write_header()
            .map_err(|e| CoreError::Encode(format!("PNG 编码失败：{e}")))?;
        writer
            .write_image_data(image.data())
            .map_err(|e| CoreError::Encode(format!("PNG 写入失败：{e}")))?;
        writer
            .finish()
            .map_err(|e| CoreError::Encode(format!("PNG 编码收尾失败：{e}")))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn encode_raw(
        width: u32,
        height: u32,
        color: png::ColorType,
        depth: png::BitDepth,
        raw: &[u8],
        palette: Option<Vec<u8>>,
        trns: Option<Vec<u8>>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(color);
        encoder.set_depth(depth);
        if let Some(palette) = palette {
            encoder.set_palette(palette);
        }
        if let Some(trns) = trns {
            encoder.set_trns(trns);
        }
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(raw).unwrap();
        writer.finish().unwrap();
        out
    }

    fn chunk_types(png: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        let mut offset = 8usize;
        while offset + 8 <= png.len() {
            let len = u32::from_be_bytes([
                png[offset],
                png[offset + 1],
                png[offset + 2],
                png[offset + 3],
            ]) as usize;
            let ty = std::str::from_utf8(&png[offset + 4..offset + 8])
                .unwrap()
                .to_owned();
            out.push(ty);
            offset += 12 + len;
        }
        out
    }

    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(12 + data.len());
        v.extend_from_slice(&(data.len() as u32).to_be_bytes());
        v.extend_from_slice(kind);
        v.extend_from_slice(data);
        v.extend_from_slice(&[0, 0, 0, 0]); // CRC; our header precheck runs first
        v
    }

    fn crc32(data: &[u8]) -> u32 {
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

    fn adler32(data: &[u8]) -> u32 {
        let mut a = 1u32;
        let mut b = 0u32;
        for &byte in data {
            a = (a + u32::from(byte)) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }

    fn chunk_crc(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(kind);
        crc_input.extend_from_slice(data);
        let mut v = Vec::with_capacity(12 + data.len());
        v.extend_from_slice(&(data.len() as u32).to_be_bytes());
        v.extend_from_slice(kind);
        v.extend_from_slice(data);
        v.extend_from_slice(&crc32(&crc_input).to_be_bytes());
        v
    }

    fn ihdr_data(width: u32, height: u32, depth: u8, color: u8, interlace: u8) -> Vec<u8> {
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[depth, color, 0, 0, interlace]);
        ihdr
    }

    /// A valid zlib stream wrapping one final stored deflate block.
    fn stored_zlib(raw: &[u8]) -> Vec<u8> {
        assert!(raw.len() <= 65_535);
        let len = raw.len() as u16;
        let mut v = Vec::new();
        v.extend_from_slice(&[0x78, 0x01]);
        v.push(0x01);
        v.extend_from_slice(&len.to_le_bytes());
        v.extend_from_slice(&(!len).to_le_bytes());
        v.extend_from_slice(raw);
        v.extend_from_slice(&adler32(raw).to_be_bytes());
        v
    }

    fn header_png(width: u32, height: u32, depth: u8, color: u8, interlace: u8) -> Vec<u8> {
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[depth, color, 0, 0, interlace]);
        let mut out = Vec::new();
        out.extend_from_slice(&PNG_SIGNATURE);
        out.extend_from_slice(&chunk(b"IHDR", &ihdr));
        out
    }

    fn px(width: u32, height: u32, pixels: &[[u8; 4]]) -> RgbaImage {
        assert_eq!(pixels.len(), (width * height) as usize);
        let mut data = Vec::with_capacity(pixels.len() * 4);
        for p in pixels {
            data.extend_from_slice(p);
        }
        RgbaImage::from_rgba(width, height, data).unwrap()
    }

    #[test]
    fn one_by_one_roundtrip() {
        let image = px(1, 1, &[[10, 20, 30, 40]]);
        let encoded = encode_png(&image).unwrap();
        assert_eq!(&encoded[..8], &PNG_SIGNATURE);
        let decoded = decode_png(&encoded, &Limits::default()).unwrap();
        assert_eq!(decoded, image);
        assert_eq!(decoded.pixel(0, 0), Some([10, 20, 30, 40]));
    }

    #[test]
    fn roundtrip_preserves_straight_alpha_values() {
        let pixels = [
            [0, 0, 0, 0],
            [255, 255, 255, 255],
            [255, 128, 64, 1],
            [200, 100, 50, 128],
            [1, 2, 3, 254],
            [0, 255, 0, 77],
        ];
        let image = px(3, 2, &pixels);
        let encoded = encode_png(&image).unwrap();
        let decoded = decode_png(&encoded, &Limits::default()).unwrap();
        assert_eq!(decoded, image);
    }

    #[test]
    fn encoding_is_deterministic_and_has_no_ancillary_chunks() {
        let image = px(
            2,
            2,
            &[
                [1, 2, 3, 4],
                [5, 6, 7, 8],
                [9, 10, 11, 12],
                [13, 14, 15, 16],
            ],
        );
        let a = encode_png(&image).unwrap();
        let b = encode_png(&image).unwrap();
        assert_eq!(a, b);
        let types = chunk_types(&a);
        assert_eq!(types.first().map(String::as_str), Some("IHDR"));
        assert_eq!(types.last().map(String::as_str), Some("IEND"));
        assert!(types
            .iter()
            .all(|t| matches!(t.as_str(), "IHDR" | "IDAT" | "IEND")));
        // IHDR: RGBA8, non-interlaced.
        assert_eq!(a[24], 8);
        assert_eq!(a[25], 6);
        assert_eq!(a[28], 0);
    }

    #[test]
    fn decode_rgb8_grayscale8_and_grayscale_alpha() {
        let limits = Limits::default();

        let rgb = encode_raw(
            2,
            1,
            png::ColorType::Rgb,
            png::BitDepth::Eight,
            &[10, 20, 30, 40, 50, 60],
            None,
            None,
        );
        let decoded = decode_png(&rgb, &limits).unwrap();
        assert_eq!(decoded, px(2, 1, &[[10, 20, 30, 255], [40, 50, 60, 255]]));

        let gray = encode_raw(
            3,
            1,
            png::ColorType::Grayscale,
            png::BitDepth::Eight,
            &[0, 128, 255],
            None,
            None,
        );
        let decoded = decode_png(&gray, &limits).unwrap();
        assert_eq!(
            decoded,
            px(
                3,
                1,
                &[[0, 0, 0, 255], [128, 128, 128, 255], [255, 255, 255, 255]]
            )
        );

        let ga = encode_raw(
            2,
            1,
            png::ColorType::GrayscaleAlpha,
            png::BitDepth::Eight,
            &[10, 255, 200, 64],
            None,
            None,
        );
        let decoded = decode_png(&ga, &limits).unwrap();
        assert_eq!(decoded, px(2, 1, &[[10, 10, 10, 255], [200, 200, 200, 64]]));
    }

    #[test]
    fn decode_palette_and_transparency() {
        let limits = Limits::default();
        let palette = vec![255, 0, 0, 0, 255, 0, 0, 0, 255];

        let indexed = encode_raw(
            2,
            2,
            png::ColorType::Indexed,
            png::BitDepth::Eight,
            &[0, 1, 2, 1],
            Some(palette.clone()),
            None,
        );
        let decoded = decode_png(&indexed, &limits).unwrap();
        assert_eq!(
            decoded,
            px(
                2,
                2,
                &[
                    [255, 0, 0, 255],
                    [0, 255, 0, 255],
                    [0, 0, 255, 255],
                    [0, 255, 0, 255],
                ]
            )
        );

        let with_trns = encode_raw(
            2,
            1,
            png::ColorType::Indexed,
            png::BitDepth::Eight,
            &[0, 1],
            Some(palette),
            Some(vec![255, 128, 0]),
        );
        let decoded = decode_png(&with_trns, &limits).unwrap();
        assert_eq!(decoded, px(2, 1, &[[255, 0, 0, 255], [0, 255, 0, 128]]));
    }

    #[test]
    fn decode_sub_byte_grayscale_and_palette() {
        let limits = Limits::default();
        // 8 pixels at 1 bit: 0,1,0,1,0,1,0,1
        let gray1 = encode_raw(
            8,
            1,
            png::ColorType::Grayscale,
            png::BitDepth::One,
            &[0b0101_0101],
            None,
            None,
        );
        let decoded = decode_png(&gray1, &limits).unwrap();
        let expected: Vec<[u8; 4]> = [0, 255, 0, 255, 0, 255, 0, 255]
            .into_iter()
            .map(|g| [g, g, g, 255])
            .collect();
        assert_eq!(decoded, px(8, 1, &expected));

        // 4 pixels at 2-bit palette indices: 0,1,2,3
        let palette = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let indexed2 = encode_raw(
            4,
            1,
            png::ColorType::Indexed,
            png::BitDepth::Two,
            &[0b00_01_10_11],
            Some(palette),
            None,
        );
        let decoded = decode_png(&indexed2, &limits).unwrap();
        assert_eq!(
            decoded,
            px(
                4,
                1,
                &[
                    [1, 2, 3, 255],
                    [4, 5, 6, 255],
                    [7, 8, 9, 255],
                    [10, 11, 12, 255],
                ]
            )
        );
    }

    #[test]
    fn decode_16_bit_strips_to_high_byte() {
        let limits = Limits::default();
        let raw: Vec<u8> = [
            0x1234u16, 0x5678, 0x9abc, 0xdef0, // pixel 0: RGBA
            0x0102, 0x0304, 0x0506, 0xff00, // pixel 1: RGBA
        ]
        .into_iter()
        .flat_map(|v| v.to_be_bytes())
        .collect();
        let png = encode_raw(
            2,
            1,
            png::ColorType::Rgba,
            png::BitDepth::Sixteen,
            &raw,
            None,
            None,
        );
        let decoded = decode_png(&png, &limits).unwrap();
        assert_eq!(
            decoded,
            px(2, 1, &[[0x12, 0x56, 0x9a, 0xde], [0x01, 0x03, 0x05, 0xff],])
        );

        let rgb_raw: Vec<u8> = [0x1234u16, 0x5678, 0x9abc, 0xdef0, 0x1111, 0x2222]
            .into_iter()
            .flat_map(|v| v.to_be_bytes())
            .collect();
        let rgb_png = encode_raw(
            2,
            1,
            png::ColorType::Rgb,
            png::BitDepth::Sixteen,
            &rgb_raw,
            None,
            None,
        );
        let decoded = decode_png(&rgb_png, &limits).unwrap();
        assert_eq!(
            decoded,
            px(2, 1, &[[0x12, 0x56, 0x9a, 0xff], [0xde, 0x11, 0x22, 0xff]])
        );

        let gray_raw: Vec<u8> = [0xabcd_u16, 0x0102]
            .into_iter()
            .flat_map(|v| v.to_be_bytes())
            .collect();
        let gray_png = encode_raw(
            2,
            1,
            png::ColorType::Grayscale,
            png::BitDepth::Sixteen,
            &gray_raw,
            None,
            None,
        );
        let decoded = decode_png(&gray_png, &limits).unwrap();
        assert_eq!(
            decoded,
            px(2, 1, &[[0xab, 0xab, 0xab, 0xff], [0x01, 0x01, 0x01, 0xff]])
        );
    }

    #[test]
    fn decode_interlaced_adam7_png() {
        // 2x2 RGBA8 interlaced. Pass 1 carries (0,0); pass 6 carries (1,0);
        // pass 7 carries row y=1 with pixels (0,1) and (1,1).
        let p00 = [10, 20, 30, 40];
        let p10 = [1, 2, 3, 4];
        let p01 = [50, 60, 70, 80];
        let p11 = [90, 100, 110, 120];
        let mut filtered = Vec::new();
        filtered.push(0);
        filtered.extend_from_slice(&p00);
        filtered.push(0);
        filtered.extend_from_slice(&p10);
        filtered.push(0);
        filtered.extend_from_slice(&p01);
        filtered.extend_from_slice(&p11);
        let idat = stored_zlib(&filtered);

        let mut png = Vec::new();
        png.extend_from_slice(&PNG_SIGNATURE);
        png.extend_from_slice(&chunk_crc(b"IHDR", &ihdr_data(2, 2, 8, 6, 1)));
        png.extend_from_slice(&chunk_crc(b"IDAT", &idat));
        png.extend_from_slice(&chunk_crc(b"IEND", &[]));

        let decoded = decode_png(&png, &Limits::default()).unwrap();
        assert_eq!(decoded, px(2, 2, &[p00, p10, p01, p11]));
    }

    #[test]
    fn reject_oversized_compressed_input() {
        let image = px(2, 2, &[[1, 2, 3, 4]; 4]);
        let png = encode_png(&image).unwrap();
        let limits = Limits {
            max_png_bytes: png.len() - 1,
            ..Limits::default()
        };
        assert!(matches!(
            decode_png(&png, &limits),
            Err(CoreError::LimitsExceeded(_))
        ));
        let exact = Limits {
            max_png_bytes: png.len(),
            ..Limits::default()
        };
        assert!(decode_png(&png, &exact).is_ok());
    }

    #[test]
    fn reject_non_png_and_truncated_inputs() {
        let limits = Limits::default();
        for bad in [
            b"".as_slice(),
            b"not a png",
            b"\x89PNG\r\n\x1a\n",
            &PNG_SIGNATURE[..],
            b"\x89PNG\r\n\x1a\x0b\x00\x00\x00\rIHDR",
        ] {
            assert!(matches!(
                decode_png(bad, &limits),
                Err(CoreError::InvalidPng(_))
            ));
        }

        let image = px(4, 4, &[[100, 150, 200, 255]; 16]);
        let valid = encode_png(&image).unwrap();
        for cut in [
            0,
            1,
            7,
            8,
            12,
            16,
            20,
            24,
            28,
            32,
            33,
            34,
            valid.len() / 2,
            valid.len() - 12,
            valid.len() - 1,
        ] {
            let truncated = &valid[..cut];
            assert!(
                decode_png(truncated, &limits).is_err(),
                "truncation at {cut} should fail"
            );
        }
    }

    #[test]
    fn reject_corrupt_crc_and_idat() {
        let limits = Limits::default();
        let image = px(8, 8, &[[10, 20, 30, 200]; 64]);
        let mut png = encode_png(&image).unwrap();

        // Corrupt IHDR CRC (last 4 bytes of the 33-byte header).
        let mut bad_crc = png.clone();
        bad_crc[30] ^= 0xff;
        assert!(matches!(
            decode_png(&bad_crc, &limits),
            Err(CoreError::InvalidPng(_))
        ));

        // Corrupt an IDAT byte.
        let idat_pos = png
            .windows(4)
            .position(|w| w == b"IDAT")
            .expect("IDAT chunk present");
        let idx = idat_pos + 4 + 2;
        png[idx] ^= 0xaa;
        assert!(decode_png(&png, &limits).is_err());
    }

    #[test]
    fn reject_header_bombs_before_allocating() {
        let limits = Limits::default();
        // Declared 100000 x 100000 pixels with no image data at all.
        let bomb = header_png(100_000, 100_000, 8, 6, 0);
        assert!(matches!(
            decode_png(&bomb, &limits),
            Err(CoreError::LimitsExceeded(_))
        ));

        // Even with unclamped limits, hard caps win.
        let loose = Limits {
            max_image_pixels: u64::MAX,
            max_image_side: u32::MAX,
            max_png_bytes: usize::MAX,
            ..Limits::default()
        };
        let hard_bomb = header_png(32_769, 1, 8, 6, 0);
        assert!(matches!(
            decode_png(&hard_bomb, &loose),
            Err(CoreError::LimitsExceeded(_))
        ));
        let hard_pixels = header_png(10_001, 10_001, 8, 6, 0);
        assert!(matches!(
            decode_png(&hard_pixels, &loose),
            Err(CoreError::LimitsExceeded(_))
        ));

        // Custom limits below the image dimensions/area.
        let small_side = header_png(33, 10, 8, 6, 0);
        let limited = Limits {
            max_image_side: 32,
            ..Limits::default()
        };
        assert!(matches!(
            decode_png(&small_side, &limited),
            Err(CoreError::LimitsExceeded(_))
        ));
        let small_area = header_png(10, 10, 8, 6, 0);
        let limited = Limits {
            max_image_pixels: 99,
            ..Limits::default()
        };
        assert!(matches!(
            decode_png(&small_area, &limited),
            Err(CoreError::LimitsExceeded(_))
        ));
    }

    #[test]
    fn reject_invalid_headers() {
        let limits = Limits::default();
        let cases = [
            header_png(0, 1, 8, 6, 0),
            header_png(1, 0, 8, 6, 0),
            header_png(1, 1, 1, 6, 0), // RGBA cannot be 1-bit
            header_png(1, 1, 8, 1, 0), // unknown color type
            header_png(1, 1, 8, 7, 0), // unknown color type
            header_png(1, 1, 4, 2, 0), // RGB cannot be 4-bit
            header_png(1, 1, 8, 3, 2), // invalid interlace method
        ];
        for (i, bytes) in cases.iter().enumerate() {
            assert!(
                matches!(decode_png(bytes, &limits), Err(CoreError::InvalidPng(_))),
                "case {i}"
            );
        }

        // Bad first-chunk length/type.
        let mut bad = header_png(1, 1, 8, 6, 0);
        bad[11] = 14;
        assert!(matches!(
            decode_png(&bad, &limits),
            Err(CoreError::InvalidPng(_))
        ));
        let mut bad = header_png(1, 1, 8, 6, 0);
        bad[12..16].copy_from_slice(b"IDAT");
        assert!(matches!(
            decode_png(&bad, &limits),
            Err(CoreError::InvalidPng(_))
        ));

        // Bad compression and filter methods.
        let mut bad = header_png(1, 1, 8, 6, 0);
        bad[26] = 1;
        assert!(matches!(
            decode_png(&bad, &limits),
            Err(CoreError::InvalidPng(_))
        ));
        let mut bad = header_png(1, 1, 8, 6, 0);
        bad[27] = 1;
        assert!(matches!(
            decode_png(&bad, &limits),
            Err(CoreError::InvalidPng(_))
        ));

        // Valid header but missing image data.
        let valid_header_only = header_png(2, 2, 8, 6, 0);
        assert!(decode_png(&valid_header_only, &limits).is_err());
    }

    #[test]
    fn encode_rejects_images_over_hard_side_cap() {
        let wide = RgbaImage::new_blank(32_769, 1).unwrap();
        assert!(matches!(
            encode_png(&wide),
            Err(CoreError::LimitsExceeded(_))
        ));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn roundtrip_random_small_images(
            width in 1u32..=12,
            height in 1u32..=12,
            seed in any::<u64>(),
        ) {
            let mut data = Vec::with_capacity((width * height * 4) as usize);
            let mut state = seed ^ 0x9e37_79b9_7f4a_7c15;
            for _ in 0..(width * height * 4) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                data.push(state as u8);
            }
            let image = RgbaImage::from_rgba(width, height, data).unwrap();
            let encoded = encode_png(&image).unwrap();
            let decoded = decode_png(&encoded, &Limits::default()).unwrap();
            prop_assert_eq!(&decoded, &image);
            prop_assert_eq!(encode_png(&decoded).unwrap(), encoded);
        }

        #[test]
        fn decode_arbitrary_bytes_never_panics(
            bytes in prop::collection::vec(any::<u8>(), 0..256),
        ) {
            let limits = Limits {
                max_image_pixels: 65_536,
                max_image_side: 512,
                max_png_bytes: 1024 * 1024,
                ..Limits::default()
            };
            // Fixed small budgets make accidental huge allocations fail fast.
            if let Ok(img) = decode_png(&bytes, &limits) {
                prop_assert!(img.width() >= 1 && img.height() >= 1);
                prop_assert!(u64::from(img.width()) * u64::from(img.height()) <= 65_536);
                prop_assert_eq!(
                    img.data().len() as u64,
                    u64::from(img.width()) * u64::from(img.height()) * 4
                );
            }
        }

        #[test]
        fn decode_mutated_png_never_panics_or_overallocates(
            width in 1u32..=8,
            height in 1u32..=8,
            seed in any::<u64>(),
            mutations in prop::collection::vec((any::<usize>(), any::<u8>()), 1..6),
        ) {
            let mut data = Vec::with_capacity((width * height * 4) as usize);
            for i in 0..(width * height * 4) {
                data.push(((seed.wrapping_mul(i as u64 + 1)) & 0xff) as u8);
            }
            let image = RgbaImage::from_rgba(width, height, data).unwrap();
            let mut encoded = encode_png(&image).unwrap();
            for (pos, value) in mutations {
                let idx = pos % encoded.len();
                encoded[idx] = value;
            }
            let limits = Limits {
                max_image_pixels: 256,
                max_image_side: 64,
                max_png_bytes: 64 * 1024,
                ..Limits::default()
            };
            if let Ok(img) = decode_png(&encoded, &limits) {
                prop_assert!(img.width() >= 1 && img.height() >= 1);
                prop_assert!(u64::from(img.width()) * u64::from(img.height()) <= 256);
                prop_assert_eq!(
                    img.data().len() as u64,
                    u64::from(img.width()) * u64::from(img.height()) * 4
                );
            }
        }
    }
}
