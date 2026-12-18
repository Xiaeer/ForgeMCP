use std::io::Cursor;

use crate::ReadCancellation;
use crate::error::{WorkspaceError, WorkspaceResult};
use crate::model::{MAX_IMAGE_BYTES, MAX_IMAGE_DIMENSION, MAX_IMAGE_PIXELS};

// Bound a single validation, including all animation frames. Decoder limits are
// supplementary: some codecs also allocate internal buffers based on dimensions.
const MAX_IMAGE_FRAMES: u32 = 1024;
const MAX_DECODE_BUFFER_BYTES: usize = MAX_IMAGE_PIXELS as usize * 4;

#[derive(Clone, Copy, Debug)]
pub(crate) struct ImageMetadata {
    pub(crate) mime_type: &'static str,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

pub(crate) fn validate_project_image(
    relative_path: &str,
    data: &[u8],
) -> WorkspaceResult<ImageMetadata> {
    validate_project_image_with_cancellation(relative_path, data, &ReadCancellation::default())
}

pub(crate) fn validate_project_image_with_cancellation(
    relative_path: &str,
    data: &[u8],
    cancellation: &ReadCancellation,
) -> WorkspaceResult<ImageMetadata> {
    cancellation.check()?;
    if data.is_empty() || data.len() > MAX_IMAGE_BYTES {
        return Err(WorkspaceError::denied(format!(
            "Image must contain 1 through {MAX_IMAGE_BYTES} bytes."
        )));
    }
    let extension = relative_path
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    let extension_mime = match extension.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => {
            return Err(WorkspaceError::denied(
                "Image extension must be .png, .jpg, .jpeg, .webp, or .gif.",
            ));
        }
    };
    let mime_type = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        "image/gif"
    } else if data.starts_with(&[0xff, 0xd8]) {
        "image/jpeg"
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        return Err(WorkspaceError::denied(
            "File signature is not a supported image format.",
        ));
    };
    if mime_type != extension_mime {
        return Err(WorkspaceError::denied(
            "Image MIME type, extension, and file signature must agree.",
        ));
    }
    let result = match mime_type {
        "image/png" => validate_png(data, cancellation),
        "image/gif" => validate_gif(data, cancellation),
        "image/jpeg" => validate_jpeg(data, cancellation),
        _ => validate_webp(data, cancellation),
    };
    cancellation.check()?;
    result
}

fn metadata(mime_type: &'static str, width: u32, height: u32) -> WorkspaceResult<ImageMetadata> {
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
    {
        return Err(WorkspaceError::denied(
            "Image dimensions exceed the configured safety limits.",
        ));
    }
    Ok(ImageMetadata {
        mime_type,
        width,
        height,
    })
}

fn check_frame_budget(image: ImageMetadata, frames: u32) -> WorkspaceResult<()> {
    if frames == 0
        || frames > MAX_IMAGE_FRAMES
        || u64::from(image.width) * u64::from(image.height) * u64::from(frames) > MAX_IMAGE_PIXELS
    {
        return Err(WorkspaceError::denied(
            "Image frame count or cumulative canvas pixels exceed the decoding limits.",
        ));
    }
    Ok(())
}

fn decode_buffer(buffer: &mut Vec<u8>, size: Option<usize>) -> WorkspaceResult<&mut [u8]> {
    let size = size
        .filter(|size| *size > 0 && *size <= MAX_DECODE_BUFFER_BYTES)
        .ok_or_else(|| {
            WorkspaceError::denied("Image decode buffer exceeds the configured limit.")
        })?;
    if size > buffer.len() {
        buffer
            .try_reserve_exact(size - buffer.len())
            .map_err(|_| WorkspaceError::denied("Image decode buffer could not be allocated."))?;
    }
    buffer.resize(size, 0);
    Ok(buffer)
}

fn invalid_image(format: &str, error: impl std::fmt::Display) -> WorkspaceError {
    WorkspaceError::denied(format!("{format} image cannot be fully decoded: {error}"))
}

fn validate_png(data: &[u8], cancellation: &ReadCancellation) -> WorkspaceResult<ImageMetadata> {
    let mut options = png::DecodeOptions::default();
    options.set_ignore_checksums(false);
    options.set_skip_ancillary_crc_failures(false);
    // Metadata is not returned by these tools; avoid decompressing text/ICC data.
    options.set_ignore_text_chunk(true);
    options.set_ignore_iccp_chunk(true);
    let mut decoder = png::Decoder::new_with_options(Cursor::new(data), options);
    decoder.set_limits(png::Limits {
        bytes: 64 * 1024 * 1024,
    });
    let info = decoder
        .read_header_info()
        .map_err(|e| invalid_image("PNG", e))?;
    let image = metadata("image/png", info.width, info.height)?;
    let frame_controls = check_png_chunks(data, cancellation)?;
    let mut reader = decoder.read_info().map_err(|e| invalid_image("PNG", e))?;
    let frames = match reader.info().animation_control {
        Some(animation) if animation.num_frames == frame_controls => {
            animation.num_frames + u32::from(reader.info().frame_control.is_none())
        }
        None if frame_controls == 0 => 1,
        _ => {
            return Err(WorkspaceError::denied(
                "PNG animation frame count is inconsistent.",
            ));
        }
    };
    check_frame_budget(image, frames)?;
    for frame in 0..frames {
        cancellation.check()?;
        if frame != 0 {
            reader
                .next_frame_info()
                .map_err(|e| invalid_image("PNG", e))?;
        }
        // Decode Adam7 passes and 16-bit samples without allocating a full canvas.
        while reader
            .next_row()
            .map_err(|e| invalid_image("PNG", e))?
            .is_some()
        {
            cancellation.check()?;
        }
    }
    reader.finish().map_err(|e| invalid_image("PNG", e))?;
    Ok(image)
}

// Preserve strict chunk boundaries and an exact final IEND. CRCs (including
// ancillary chunks) and compressed pixel streams are checked by the decoder.
fn check_png_chunks(data: &[u8], cancellation: &ReadCancellation) -> WorkspaceResult<u32> {
    let mut offset = 8usize;
    let mut frame_controls = 0;
    while let Some(header) = data.get(offset..offset + 8) {
        cancellation.check()?;
        let length = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        let end = offset
            .checked_add(12)
            .and_then(|value| value.checked_add(length))
            .filter(|end| *end <= data.len())
            .ok_or_else(|| WorkspaceError::denied("PNG image has a truncated chunk."))?;
        match &header[4..] {
            b"fcTL" => frame_controls += 1,
            b"IEND" if length == 0 && end == data.len() => return Ok(frame_controls),
            b"IEND" => {
                return Err(WorkspaceError::denied(
                    "PNG image has an invalid IEND chunk.",
                ));
            }
            _ => {}
        }
        offset = end;
    }
    Err(WorkspaceError::denied("PNG image is incomplete."))
}

fn validate_gif(data: &[u8], cancellation: &ReadCancellation) -> WorkspaceResult<ImageMetadata> {
    if data.last() != Some(&0x3b) {
        return Err(WorkspaceError::denied("GIF image is missing its trailer."));
    }
    let mut options = gif::DecodeOptions::new();
    options.check_frame_consistency(true);
    options.check_lzw_end_code(true);
    options.set_color_output(gif::ColorOutput::RGBA);
    options.set_memory_limit(gif::MemoryLimit::Bytes(
        (MAX_DECODE_BUFFER_BYTES as u64).try_into().unwrap(),
    ));
    let mut decoder = options
        .read_info(data)
        .map_err(|e| invalid_image("GIF", e))?;
    let image = metadata("image/gif", decoder.width().into(), decoder.height().into())?;
    let mut frames = 0;
    let mut buffer = Vec::new();
    while let Some(frame) = decoder
        .next_frame_info()
        .map_err(|e| invalid_image("GIF", e))?
    {
        cancellation.check()?;
        metadata("image/gif", frame.width.into(), frame.height.into())?;
        frames += 1;
        check_frame_budget(image, frames)?;
        let size = usize::from(frame.width) * usize::from(frame.height) * 4;
        decoder
            .read_into_buffer(decode_buffer(&mut buffer, Some(size))?)
            .map_err(|e| invalid_image("GIF", e))?;
    }
    check_frame_budget(image, frames)?;
    Ok(image)
}

fn validate_jpeg(data: &[u8], cancellation: &ReadCancellation) -> WorkspaceResult<ImageMetadata> {
    use zune_jpeg::zune_core::{bytestream::ZCursor, options::DecoderOptions};

    if !data.ends_with(&[0xff, 0xd9]) {
        return Err(WorkspaceError::denied(
            "JPEG image is missing its end marker.",
        ));
    }
    check_jpeg_scans(data, cancellation)?;
    let options = DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(MAX_IMAGE_DIMENSION as usize)
        .set_max_height(MAX_IMAGE_DIMENSION as usize)
        .jpeg_set_max_scans(100);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), options);
    decoder
        .decode_headers()
        .map_err(|e| invalid_image("JPEG", e))?;
    let info = decoder
        .info()
        .ok_or_else(|| WorkspaceError::denied("JPEG image is missing its frame header."))?;
    let image = metadata("image/jpeg", info.width.into(), info.height.into())?;
    cancellation.check()?;
    let mut buffer = Vec::new();
    decoder
        .decode_into(decode_buffer(&mut buffer, decoder.output_buffer_size())?)
        .map_err(|e| invalid_image("JPEG", e))?;
    Ok(image)
}

// JPEG decoders can synthesize pixels when entropy data is missing. Require
// nonempty scans independently, and bound progressive scan work before decoding.
fn check_jpeg_scans(data: &[u8], cancellation: &ReadCancellation) -> WorkspaceResult<()> {
    let invalid = || WorkspaceError::denied("JPEG image has missing or invalid scan data.");
    let mut offset = 2usize;
    let mut scans = 0;
    while data.get(offset) == Some(&0xff) {
        cancellation.check()?;
        while data.get(offset) == Some(&0xff) {
            if offset.is_multiple_of(4096) {
                cancellation.check()?;
            }
            offset += 1;
        }
        let marker = *data.get(offset).ok_or_else(invalid)?;
        offset += 1;
        if marker == 0xd9 {
            return if scans > 0 && offset == data.len() {
                Ok(())
            } else {
                Err(invalid())
            };
        }
        if marker == 0x01 {
            continue;
        }
        if marker == 0 || (0xd0..=0xd8).contains(&marker) {
            return Err(invalid());
        }
        let length = data.get(offset..offset + 2).ok_or_else(invalid)?;
        let length = usize::from(u16::from_be_bytes(length.try_into().unwrap()));
        if length < 2 {
            return Err(invalid());
        }
        offset = offset
            .checked_add(length)
            .filter(|end| *end <= data.len())
            .ok_or_else(invalid)?;
        if marker != 0xda {
            continue;
        }
        scans += 1;
        if scans > 100 {
            return Err(WorkspaceError::denied(
                "JPEG image exceeds the scan decoding limit.",
            ));
        }
        let mut has_entropy = false;
        while let Some(&byte) = data.get(offset) {
            if offset.is_multiple_of(4096) {
                cancellation.check()?;
            }
            if byte != 0xff {
                has_entropy = true;
                offset += 1;
            } else {
                let mut marker_offset = offset + 1;
                while data.get(marker_offset) == Some(&0xff) {
                    if marker_offset.is_multiple_of(4096) {
                        cancellation.check()?;
                    }
                    marker_offset += 1;
                }
                match data.get(marker_offset) {
                    Some(0) => {
                        has_entropy = true;
                        offset = marker_offset + 1;
                    }
                    Some(0xd0..=0xd7) => offset = marker_offset + 1,
                    _ => break,
                }
            }
        }
        if !has_entropy {
            return Err(invalid());
        }
    }
    Err(invalid())
}

fn validate_webp(data: &[u8], cancellation: &ReadCancellation) -> WorkspaceResult<ImageMetadata> {
    check_webp_chunks(data, cancellation)?;
    let mut decoder =
        image_webp::WebPDecoder::new(Cursor::new(data)).map_err(|e| invalid_image("WebP", e))?;
    let (width, height) = decoder.dimensions();
    let image = metadata("image/webp", width, height)?;
    let frames = if decoder.is_animated() {
        decoder.num_frames()
    } else {
        1
    };
    check_frame_budget(image, frames)?;
    decoder.set_memory_limit(MAX_DECODE_BUFFER_BYTES);
    let mut buffer = Vec::new();
    let buffer = decode_buffer(&mut buffer, decoder.output_buffer_size())?;
    if decoder.is_animated() {
        for _ in 0..frames {
            cancellation.check()?;
            decoder
                .read_frame(buffer)
                .map_err(|e| invalid_image("WebP", e))?;
        }
    } else {
        cancellation.check()?;
        decoder
            .read_image(buffer)
            .map_err(|e| invalid_image("WebP", e))?;
    }
    Ok(image)
}

fn check_webp_chunks(data: &[u8], cancellation: &ReadCancellation) -> WorkspaceResult<()> {
    let declared_size = u32::from_le_bytes(data[4..8].try_into().unwrap());
    if u64::from(declared_size) + 8 != data.len() as u64 {
        return Err(WorkspaceError::denied(
            "WebP image has a damaged RIFF header.",
        ));
    }
    check_webp_frame_chunks(&data[12..], None, cancellation)
}

// VP8 decoders may allocate from their own dimensions before comparing them
// with VP8X/ANMF. Check every embedded frame header before invoking a decoder.
fn check_webp_frame_chunks(
    data: &[u8],
    mut expected: Option<ImageMetadata>,
    cancellation: &ReadCancellation,
) -> WorkspaceResult<()> {
    let subframe = expected.is_some();
    let invalid = || WorkspaceError::denied("WebP image has inconsistent frame headers.");
    let u24 = |bytes: &[u8]| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]);
    let mut offset = 0usize;
    while let Some(header) = data.get(offset..offset + 8) {
        cancellation.check()?;
        let length = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        let end = offset
            .checked_add(8)
            .and_then(|value| value.checked_add(length))
            .and_then(|value| value.checked_add(length & 1))
            .filter(|end| *end <= data.len())
            .ok_or_else(|| WorkspaceError::denied("WebP image has a truncated chunk."))?;
        let body = &data[offset + 8..offset + 8 + length];
        match &header[..4] {
            b"VP8X" if !subframe && offset == 0 && length == 10 => {
                expected = Some(metadata(
                    "image/webp",
                    u24(&body[4..7]) + 1,
                    u24(&body[7..10]) + 1,
                )?);
            }
            b"ANMF" if !subframe && length >= 16 => {
                let canvas = expected.ok_or_else(invalid)?;
                let frame = metadata("image/webp", u24(&body[6..9]) + 1, u24(&body[9..12]) + 1)?;
                if u24(&body[..3]) * 2 + frame.width > canvas.width
                    || u24(&body[3..6]) * 2 + frame.height > canvas.height
                {
                    return Err(invalid());
                }
                check_webp_frame_chunks(&body[16..], Some(frame), cancellation)?;
            }
            b"VP8X" | b"ANMF" => return Err(invalid()),
            b"VP8 " | b"VP8L" => {
                let (width, height) = if &header[..4] == b"VP8 " && length >= 10 {
                    (
                        u16::from_le_bytes(body[6..8].try_into().unwrap()) as u32 & 0x3fff,
                        u16::from_le_bytes(body[8..10].try_into().unwrap()) as u32 & 0x3fff,
                    )
                } else if &header[..4] == b"VP8L" && length >= 5 {
                    let bits = u32::from_le_bytes(body[1..5].try_into().unwrap());
                    (1 + (bits & 0x3fff), 1 + ((bits >> 14) & 0x3fff))
                } else {
                    return Err(invalid());
                };
                metadata("image/webp", width, height)?;
                if expected.is_some_and(|image| (image.width, image.height) != (width, height)) {
                    return Err(invalid());
                }
            }
            _ => {}
        }
        offset = end;
    }
    if offset != data.len() {
        return Err(WorkspaceError::denied(
            "WebP image has a damaged chunk header.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = include_bytes!("../tests/fixtures/images/rgb.png");
    const JPEG: &[u8] = include_bytes!("../tests/fixtures/images/baseline.jpg");
    const WEBP: &[u8] = include_bytes!("../tests/fixtures/images/lossless.webp");
    const GIF: &[u8] = include_bytes!("../tests/fixtures/images/animated.gif");
    const APNG: &[u8] = include_bytes!("../tests/fixtures/images/animated.png");
    const ANIMATED_WEBP: &[u8] = include_bytes!("../tests/fixtures/images/animated.webp");

    #[test]
    fn accepts_decodable_images_and_animations() {
        for (name, data, mime) in [
            ("rgb.PNG", PNG, "image/png"),
            (
                "adam7.png",
                include_bytes!("../tests/fixtures/images/adam7.png"),
                "image/png",
            ),
            (
                "gray16.png",
                include_bytes!("../tests/fixtures/images/gray16.png"),
                "image/png",
            ),
            ("baseline.jpg", JPEG, "image/jpeg"),
            (
                "restart.jpg",
                include_bytes!("../tests/fixtures/images/restart.jpg"),
                "image/jpeg",
            ),
            (
                "progressive.jpeg",
                include_bytes!("../tests/fixtures/images/progressive.jpg"),
                "image/jpeg",
            ),
            ("lossless.webp", WEBP, "image/webp"),
            (
                "lossy.webp",
                include_bytes!("../tests/fixtures/images/lossy.webp"),
                "image/webp",
            ),
            ("animated.png", APNG, "image/png"),
            (
                "animated-default.png",
                include_bytes!("../tests/fixtures/images/animated-default.png"),
                "image/png",
            ),
            ("animated.gif", GIF, "image/gif"),
            ("animated.webp", ANIMATED_WEBP, "image/webp"),
        ] {
            let image =
                validate_project_image(name, data).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(
                (image.mime_type, image.width, image.height),
                (mime, 16, 16),
                "{name}"
            );
        }
    }

    #[test]
    fn accepts_frozen_one_pixel_png() {
        let png = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
        ).unwrap();
        let image = validate_project_image("pixel.png", &png).unwrap();
        assert_eq!(
            (image.mime_type, image.width, image.height),
            ("image/png", 1, 1)
        );
    }

    #[test]
    fn rejects_images_without_pixel_data() {
        let png = [&PNG[..33], &PNG[PNG.len() - 12..]].concat();
        let gif = b"GIF89a\x01\x00\x01\x00\x00\x00\x00\x3b".to_vec();
        let jpeg = vec![
            0xff, 0xd8, 0xff, 0xc0, 0x00, 0x07, 0x08, 0x00, 0x02, 0x00, 0x01, 0xff, 0xd9,
        ];
        let mut webp = vec![0; 30];
        webp[..4].copy_from_slice(b"RIFF");
        webp[4..8].copy_from_slice(&22u32.to_le_bytes());
        webp[8..16].copy_from_slice(b"WEBPVP8X");
        webp[16..20].copy_from_slice(&10u32.to_le_bytes());
        for (extension, data) in [("png", png), ("gif", gif), ("jpeg", jpeg), ("webp", webp)] {
            assert!(
                validate_project_image(&format!("empty.{extension}"), &data).is_err(),
                "{extension}"
            );
        }
    }

    #[test]
    fn rejects_mime_extension_mismatch() {
        assert!(validate_project_image("pixel.jpg", PNG).is_err());
    }

    fn png_chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut chunk = (body.len() as u32).to_be_bytes().to_vec();
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(body);
        let mut crc = u32::MAX;
        for byte in &chunk[4..] {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ if crc & 1 == 1 { 0xedb8_8320 } else { 0 };
            }
        }
        chunk.extend_from_slice(&(!crc).to_be_bytes());
        chunk
    }

    fn replace_png_chunk(data: &[u8], kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut result = data[..8].to_vec();
        let mut offset = 8;
        let mut replaced = false;
        while offset < data.len() {
            let length = u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap()) as usize;
            let end = offset + 12 + length;
            if &data[offset + 4..offset + 8] == kind {
                result.extend(png_chunk(kind, body));
                replaced = true;
            } else {
                result.extend_from_slice(&data[offset..end]);
            }
            offset = end;
        }
        assert!(replaced);
        result
    }

    fn gif_frames(count: usize, width: u16, height: u16) -> Vec<u8> {
        let mut data = Vec::new();
        {
            let mut encoder =
                gif::Encoder::new(&mut data, width, height, &[0, 0, 0, 255, 255, 255]).unwrap();
            let frame = gif::Frame {
                width: 1,
                height: 1,
                buffer: std::borrow::Cow::Borrowed(&[0]),
                ..Default::default()
            };
            for _ in 0..count {
                encoder.write_frame(&frame).unwrap();
            }
        }
        data
    }

    #[test]
    fn rejects_missing_or_corrupt_compressed_pixels_with_valid_outer_structure() {
        for body in [&[][..], b"not a zlib stream"] {
            assert!(
                validate_project_image("corrupt.png", &replace_png_chunk(PNG, b"IDAT", body))
                    .is_err()
            );
        }
        let sos = JPEG
            .windows(2)
            .position(|bytes| bytes == [0xff, 0xda])
            .unwrap();
        let end = sos
            + 2
            + usize::from(u16::from_be_bytes(
                JPEG[sos + 2..sos + 4].try_into().unwrap(),
            ));
        let jpeg = [&JPEG[..end], &[0xff, 0xd9]].concat();
        assert!(validate_project_image("missing-scan.jpg", &jpeg).is_err());

        let mut webp = WEBP[..26].to_vec();
        webp[4..8].copy_from_slice(&18u32.to_le_bytes());
        webp[16..20].copy_from_slice(&6u32.to_le_bytes());
        assert!(validate_project_image("missing-pixels.webp", &webp).is_err());

        let mut gif = gif_frames(1, 1, 1);
        let frame = gif.iter().rposition(|byte| *byte == 0x2c).unwrap();
        gif.truncate(frame + 11);
        gif.extend_from_slice(&[0, 0x3b]);
        assert!(validate_project_image("missing-pixels.gif", &gif).is_err());
    }

    #[test]
    fn rejects_corrupt_later_animation_frames() {
        // Retain the fdAT sequence number and valid CRC, but remove compressed pixels.
        let fdat = APNG.windows(4).position(|bytes| bytes == b"fdAT").unwrap();
        let png = replace_png_chunk(APNG, b"fdAT", &APNG[fdat + 4..fdat + 8]);
        assert!(validate_project_image("later-frame.png", &png).is_err());

        let mut gif = gif_frames(2, 1, 1);
        let frame = gif.iter().rposition(|byte| *byte == 0x2c).unwrap();
        gif[frame + 10] = 1; // Invalid LZW minimum code size in the second frame.
        assert!(validate_project_image("later-frame.gif", &gif).is_err());

        let mut webp = ANIMATED_WEBP.to_vec();
        let vp8l = webp.windows(4).rposition(|bytes| bytes == b"VP8L").unwrap();
        webp[vp8l + 8] = 0; // Invalid lossless signature in the second frame.
        assert!(validate_project_image("later-frame.webp", &webp).is_err());
    }

    #[test]
    fn rejects_webp_inner_dimensions_before_decoder_allocation() {
        let lossy = include_bytes!("../tests/fixtures/images/lossy.webp");
        let mut extended = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0\x0f\0\0\x0f\0\0".to_vec();
        extended.extend_from_slice(&lossy[12..]);
        let length = (extended.len() - 8) as u32;
        extended[4..8].copy_from_slice(&length.to_le_bytes());
        assert!(validate_project_image("extended.webp", &extended).is_ok());
        // VP8X declares 16 x 16 but the inner VP8 requests 8192 x 8192.
        extended[44..46].copy_from_slice(&8192u16.to_le_bytes());
        extended[46..48].copy_from_slice(&8192u16.to_le_bytes());
        assert_eq!(
            validate_project_image("mismatch.webp", &extended)
                .unwrap_err()
                .message(),
            "WebP image has inconsistent frame headers."
        );

        let mut animated = ANIMATED_WEBP.to_vec();
        let vp8l = animated
            .windows(4)
            .rposition(|bytes| bytes == b"VP8L")
            .unwrap();
        animated[vp8l + 9] ^= 1;
        assert_eq!(
            validate_project_image("frame-mismatch.webp", &animated)
                .unwrap_err()
                .message(),
            "WebP image has inconsistent frame headers."
        );
    }

    #[test]
    fn rejects_jpeg_scan_bombs_before_decoder_work() {
        let mut jpeg = vec![0xff, 0xd8];
        for _ in 0..101 {
            jpeg.extend_from_slice(&[0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0, 0x55]);
        }
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        assert_eq!(
            validate_project_image("too-many-scans.jpg", &jpeg)
                .unwrap_err()
                .message(),
            "JPEG image exceeds the scan decoding limit."
        );
    }

    #[test]
    fn preserves_checksum_and_container_checks() {
        let ancillary = png_chunk(b"tEXt", b"Comment\0unchanged metadata");
        let mut png = [&PNG[..PNG.len() - 12], &ancillary, &PNG[PNG.len() - 12..]].concat();
        assert!(validate_project_image("ancillary.png", &png).is_ok());
        png[PNG.len() - 12 + 8] ^= 1;
        assert!(validate_project_image("bad-crc.png", &png).is_err());
        let idat = PNG.windows(4).position(|bytes| bytes == b"IDAT").unwrap();
        let length = u32::from_be_bytes(PNG[idat - 4..idat].try_into().unwrap()) as usize;
        let mut body = PNG[idat + 4..idat + 4 + length].to_vec();
        *body.last_mut().unwrap() ^= 1;
        assert!(
            validate_project_image("bad-adler.png", &replace_png_chunk(PNG, b"IDAT", &body))
                .is_err()
        );
        assert!(validate_project_image("trailing.png", &[PNG, b"trailing"].concat()).is_err());
        assert!(validate_project_image("no-end.png", &PNG[..PNG.len() - 12]).is_err());
        assert!(validate_project_image("bad-riff.webp", &WEBP[..WEBP.len() - 1]).is_err());
        assert!(validate_project_image("not-image.png", b"not an image").is_err());
    }

    #[test]
    fn rejects_dimension_and_animation_bombs_before_pixel_decode() {
        for (width, height) in [(0u32, 1u32), (16_385, 1), (16_384, 4_097)] {
            let mut header = PNG[16..29].to_vec();
            header[..4].copy_from_slice(&width.to_be_bytes());
            header[4..8].copy_from_slice(&height.to_be_bytes());
            assert!(
                validate_project_image("oversize.png", &replace_png_chunk(PNG, b"IHDR", &header))
                    .is_err()
            );
        }
        // Tiny frames on a large canvas must not bypass the cumulative work limit.
        assert!(
            validate_project_image(
                "too-many.gif",
                &gif_frames(MAX_IMAGE_FRAMES as usize + 1, 1, 1)
            )
            .is_err()
        );
        assert!(validate_project_image("too-large.gif", &gif_frames(2, 8_192, 8_192)).is_err());
        assert!(
            validate_project_image("boundary.gif", &gif_frames(MAX_IMAGE_FRAMES as usize, 1, 1))
                .is_ok()
        );
        let mut webp = ANIMATED_WEBP.to_vec();
        webp[24..27].copy_from_slice(&[0xff, 0x1f, 0]);
        webp[27..30].copy_from_slice(&[0xff, 0x1f, 0]);
        let error = validate_project_image("too-large.webp", &webp).unwrap_err();
        assert!(error.to_string().contains("cumulative canvas pixels"));
    }
}
