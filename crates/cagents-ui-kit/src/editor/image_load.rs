//! Safe, decompression-bomb-resistant raster image decoding, EXIF orientation,
//! and GPU-safe tile slicing for the native file viewer.

use std::io::Cursor;
use std::sync::Arc;

use image::{ColorType, ImageDecoder, ImageError, ImageFormat, metadata::Orientation};

use super::{
    FileContent, IMAGE_TILE_SIZE, ImageTile, MAX_IMAGE_DECODE_BYTES, MAX_IMAGE_PIXELS,
    MAX_IMAGE_SIDE, check_image_dimensions,
};

/// Decodes a raster image with header pre-checks, bounded decoder memory,
/// EXIF orientation, and GPU-safe tile slicing.
pub(super) fn decode_raster(bytes: &[u8], format: ImageFormat) -> Result<FileContent, String> {
    let (decoded_bytes, effective_format, pre_orientation, ico_size) = match format {
        ImageFormat::WebP => {
            let (container, exif) = precheck_webp(bytes)?;
            let orientation = exif
                .and_then(Orientation::from_exif_chunk)
                .unwrap_or(Orientation::NoTransforms);
            (container, format, Some(orientation), None)
        }
        ImageFormat::Ico => match precheck_ico_png(bytes)? {
            Some((png, size)) => (
                png,
                ImageFormat::Png,
                Some(Orientation::NoTransforms),
                Some(size),
            ),
            None => (bytes, format, None, None),
        },
        _ => (bytes, format, None, None),
    };

    if effective_format == ImageFormat::Png {
        precheck_png_ihdr(decoded_bytes)?;
    }

    let mut reader = image::ImageReader::with_format(Cursor::new(decoded_bytes), effective_format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_BYTES);
    reader.limits(limits);

    let mut decoder = reader.into_decoder().map_err(format_decode_error)?;
    let (raw_width, raw_height) = decoder.dimensions();
    check_image_dimensions(raw_width, raw_height)?;
    if decoder.total_bytes() > MAX_IMAGE_DECODE_BYTES {
        return Err(format!(
            "Image ({raw_width} × {raw_height} pixels) exceeds the safe preview memory limit."
        ));
    }

    if let Some((expected_w, expected_h)) = ico_size
        && (expected_w != raw_width.min(256)
            || expected_h != raw_height.min(256)
            || decoder.color_type() != ColorType::Rgba8)
    {
        return Err("ICO embedded PNG does not match its directory entry.".into());
    }

    let orientation = pre_orientation
        .unwrap_or_else(|| decoder.orientation().unwrap_or(Orientation::NoTransforms));

    let decoded = image::DynamicImage::from_decoder(decoder).map_err(format_decode_error)?;
    // Convert to RGBA8 before applying orientation so rotation scratch stays
    // bounded to 4 bytes/pixel even for 16-bit inputs.
    let mut rgba_image = image::DynamicImage::ImageRgba8(decoded.into_rgba8());
    rgba_image.apply_orientation(orientation);
    let rgba = rgba_image.into_rgba8();
    let (width, height) = rgba.dimensions();
    let raw = rgba.into_raw();
    let has_transparency = rgba_has_transparency(&raw);
    let tiles = tile_rgba(width, height, raw);

    Ok(FileContent::Image {
        width,
        height,
        file_bytes: bytes.len() as u64,
        has_transparency,
        tiles,
    })
}

/// Returns `true` if any pixel in an RGBA8 buffer has alpha `< 255`.
pub(super) fn rgba_has_transparency(rgba: &[u8]) -> bool {
    rgba.chunks_exact(4).any(|pixel| pixel[3] < 255)
}

/// Partitions an RGBA8 image into GPU-safe tiles no larger than
/// [`IMAGE_TILE_SIZE`] on either axis.
///
/// Images that already fit within a single tile are returned as one tile with
/// zero extra copying.
pub(super) fn tile_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Vec<ImageTile> {
    if width <= IMAGE_TILE_SIZE && height <= IMAGE_TILE_SIZE {
        return vec![ImageTile {
            x: 0,
            y: 0,
            width,
            height,
            rgba: Arc::from(rgba),
        }];
    }
    let cols = width.div_ceil(IMAGE_TILE_SIZE);
    let rows = height.div_ceil(IMAGE_TILE_SIZE);
    let row_stride = width as usize * 4;
    let mut tiles = Vec::with_capacity((cols as usize).saturating_mul(rows as usize));

    if cols == 1 {
        // Vertical strips (e.g. tall full-page screenshots) are contiguous in memory.
        for row in 0..rows {
            let y = row * IMAGE_TILE_SIZE;
            let tile_h = IMAGE_TILE_SIZE.min(height - y);
            let start = y as usize * row_stride;
            let end = start + tile_h as usize * row_stride;
            tiles.push(ImageTile {
                x: 0,
                y,
                width,
                height: tile_h,
                rgba: Arc::from(rgba[start..end].to_vec()),
            });
        }
    } else {
        for row in 0..rows {
            let y = row * IMAGE_TILE_SIZE;
            let tile_h = IMAGE_TILE_SIZE.min(height - y);
            for col in 0..cols {
                let x = col * IMAGE_TILE_SIZE;
                let tile_w = IMAGE_TILE_SIZE.min(width - x);
                let tile_stride = tile_w as usize * 4;
                let mut buf = Vec::with_capacity(tile_stride * tile_h as usize);
                for dy in 0..tile_h {
                    let src = (y + dy) as usize * row_stride + x as usize * 4;
                    buf.extend_from_slice(&rgba[src..src + tile_stride]);
                }
                tiles.push(ImageTile {
                    x,
                    y,
                    width: tile_w,
                    height: tile_h,
                    rgba: Arc::from(buf),
                });
            }
        }
    }
    tiles
}

fn format_decode_error(error: ImageError) -> String {
    match error {
        ImageError::Limits(_) => {
            let max_mp = MAX_IMAGE_PIXELS / (1024 * 1024);
            format!(
                "Image exceeds the safe preview limit (up to {MAX_IMAGE_SIDE} px per side and {max_mp} MP)."
            )
        }
        other => other.to_string(),
    }
}

/// Checks PNG IHDR dimensions before constructing the PNG decoder so huge
/// decompression bombs are rejected before any row buffer or metadata alloc.
fn precheck_png_ihdr(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return Ok(());
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    check_image_dimensions(width, height)
}

fn riff_chunk(bytes: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let length = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
    let end = 8usize.checked_add(length)?;
    let rest = bytes.get(end.checked_add(length & 1)?..)?;
    Some((&bytes[..4], &bytes[8..end], rest))
}

fn plus_one(bytes: &[u8]) -> u32 {
    1 + u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0])
}

fn vp8_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let header = bytes.get(..10)?;
    if header[0] & 1 != 0 || &header[3..6] != b"\x9d\x01\x2a" {
        return None;
    }
    let axis =
        |offset| u32::from(u16::from_le_bytes([header[offset], header[offset + 1]]) & 0x3fff);
    Some((axis(6), axis(8)))
}

fn check_webp_first_frame(frame: &[u8]) -> Result<(), String> {
    let width = plus_one(frame.get(6..9).ok_or("Truncated WebP animation frame.")?);
    let height = plus_one(frame.get(9..12).ok_or("Truncated WebP animation frame.")?);
    check_image_dimensions(width, height)?;
    let (kind, payload, rest) =
        riff_chunk(frame.get(16..).ok_or("Truncated WebP animation frame.")?)
            .ok_or("Invalid WebP animation frame chunk.")?;
    let payload = match kind {
        b"VP8L" => return Ok(()),
        b"VP8 " => payload,
        b"ALPH" => {
            let (kind, payload, _) =
                riff_chunk(rest).ok_or("Invalid WebP alpha animation frame chunk.")?;
            if kind != b"VP8 " {
                return Err("Invalid WebP animation frame payload.".into());
            }
            payload
        }
        _ => return Err("Unsupported WebP animation frame payload.".into()),
    };
    let (vp8_w, vp8_h) = vp8_size(payload).ok_or("Invalid WebP VP8 keyframe header.")?;
    if (vp8_w, vp8_h) != (width, height) {
        return Err("WebP animation frame dimensions do not match its header.".into());
    }
    Ok(())
}

fn precheck_webp(bytes: &[u8]) -> Result<(&[u8], Option<&[u8]>), String> {
    let length = u32::from_le_bytes(
        bytes
            .get(4..8)
            .and_then(|b| b.try_into().ok())
            .ok_or("Truncated WebP header.")?,
    ) as usize;
    let end = 8usize
        .checked_add(length)
        .ok_or("WebP container length overflow.")?;
    let container = bytes.get(..end).ok_or("Truncated WebP container.")?;
    let mut chunks = container.get(12..).ok_or("Truncated WebP header.")?;
    let (kind, header, _) = riff_chunk(chunks).ok_or("Invalid WebP chunk.")?;
    let (canvas, animated) = if kind == b"VP8X" {
        let width = plus_one(header.get(4..7).ok_or("Truncated WebP VP8X header.")?);
        let height = plus_one(header.get(7..10).ok_or("Truncated WebP VP8X header.")?);
        check_image_dimensions(width, height)?;
        (Some((width, height)), header[0] & 2 != 0)
    } else {
        (None, false)
    };

    let (mut exif, mut vp8, mut frame) = (None, None, None);
    while !chunks.is_empty() {
        let (kind, payload, rest) = riff_chunk(chunks).ok_or("Malformed WebP chunk.")?;
        match kind {
            b"EXIF" => {
                exif.get_or_insert(payload);
            }
            b"VP8 " => {
                vp8.get_or_insert(payload);
            }
            b"ANMF" => {
                frame.get_or_insert(payload);
            }
            _ => {}
        }
        chunks = rest;
    }

    if animated {
        check_webp_first_frame(frame.ok_or("Animated WebP is missing its first frame.")?)?;
    } else if let Some(payload) = vp8 {
        let (width, height) = vp8_size(payload).ok_or("Invalid WebP VP8 header.")?;
        check_image_dimensions(width, height)?;
        if canvas.is_some_and(|size| size != (width, height)) {
            return Err("WebP VP8 dimensions do not match its container.".into());
        }
    }
    Ok((container, canvas.and(exif)))
}

type EmbeddedPng<'a> = (&'a [u8], (u32, u32));

fn precheck_ico_png(bytes: &[u8]) -> Result<Option<EmbeddedPng<'_>>, String> {
    let count = u16::from_le_bytes(
        bytes
            .get(4..6)
            .and_then(|b| b.try_into().ok())
            .ok_or("Truncated ICO header.")?,
    ) as usize;
    let directory = bytes
        .get(6..6 + count * 16)
        .ok_or("Truncated ICO directory.")?;
    let dimension = |value| if value == 0 { 256 } else { u32::from(value) };
    let depth = |entry: &[u8]| u16::from_le_bytes([entry[6], entry[7]]);
    let score = |entry: &[u8]| (depth(entry), dimension(entry[0]) * dimension(entry[1]));
    let mut entries = directory.chunks_exact(16);
    let mut selected = entries.next_back().ok_or("ICO contains no entries.")?;
    for entry in std::iter::once(selected).chain(entries) {
        if u16::from_le_bytes([entry[4], entry[5]]) > 256 || depth(entry) > 256 {
            return Err("Invalid ICO color plane or bit depth.".into());
        }
        if score(entry) > score(selected) {
            selected = entry;
        }
    }
    let length = u32::from_le_bytes(selected[8..12].try_into().unwrap()) as usize;
    if length < 8 {
        return Err("Truncated ICO entry.".into());
    }
    let start = u32::from_le_bytes(selected[12..16].try_into().unwrap()) as usize;
    let end = start
        .checked_add(length)
        .ok_or("ICO entry offset overflow.")?;
    let embedded = bytes
        .get(start..end)
        .ok_or("ICO entry exceeds file size.")?;
    Ok(embedded
        .starts_with(b"\x89PNG\r\n\x1a\n")
        .then_some((embedded, (dimension(selected[0]), dimension(selected[1])))))
}
