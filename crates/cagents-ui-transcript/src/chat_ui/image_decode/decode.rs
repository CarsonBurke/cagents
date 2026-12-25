//! Format checks for limits the image reader cannot apply at construction.
use super::{MAX_DECODE_BYTES, MAX_PIXELS, MAX_SIDE};
use image::{ColorType, ImageDecoder, ImageFormat, metadata::Orientation};
use std::io::Cursor;

/// Why an image isn't decoded here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Undecodable {
    Damaged,
    /// Past the limits on its sides, its pixels or its decoded bytes.
    TooLarge,
}

pub(super) fn check_size(width: u32, height: u32) -> Result<(), Undecodable> {
    if width == 0 || height == 0 {
        Err(Undecodable::Damaged)
    } else if fits(width, height) {
        Ok(())
    } else {
        Err(Undecodable::TooLarge)
    }
}

pub(super) fn fits(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_SIDE
        && height <= MAX_SIDE
        && u64::from(width) * u64::from(height) <= MAX_PIXELS
}

pub(super) fn decoder(
    bytes: &[u8],
) -> Result<(impl ImageDecoder + '_, Option<Orientation>), Undecodable> {
    let format = image::guess_format(bytes).map_err(|_| Undecodable::Damaged)?;
    let (bytes, format, orientation, ico_size) = match format {
        ImageFormat::WebP => {
            let (container, exif, size) = webp(bytes).ok_or(Undecodable::Damaged)?;
            if let Some((width, height)) = size {
                check_size(width, height)?;
            }
            let orientation = exif
                .and_then(Orientation::from_exif_chunk)
                .unwrap_or(Orientation::NoTransforms);
            (container, format, Some(orientation), None)
        }
        ImageFormat::Ico => match ico_png(bytes).ok_or(Undecodable::Damaged)? {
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
    if format == ImageFormat::Png {
        // Check the product before read_info can reserve row buffers or
        // inflate metadata. The PNG decoder still validates the header/CRC.
        let side = |offset: usize| {
            bytes
                .get(offset..)
                .and_then(|rest| rest.first_chunk::<4>())
                .map(|side| u32::from_be_bytes(*side))
                .ok_or(Undecodable::Damaged)
        };
        check_size(side(16)?, side(20)?)?;
    }
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|error| match error {
        image::ImageError::Limits(_) => Undecodable::TooLarge,
        _ => Undecodable::Damaged,
    })?;
    if let Some((width, height)) = ico_size {
        // Match the ICO wrapper's checks on the selected PNG.
        let (actual_width, actual_height) = decoder.dimensions();
        if width != actual_width.min(256)
            || height != actual_height.min(256)
            || decoder.color_type() != ColorType::Rgba8
        {
            return Err(Undecodable::Damaged);
        }
    }
    Ok((decoder, orientation))
}

fn chunk(bytes: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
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

fn check_first_frame(frame: &[u8]) -> Option<()> {
    let width = plus_one(frame.get(6..9)?);
    let height = plus_one(frame.get(9..12)?);
    let (kind, payload, rest) = chunk(frame.get(16..)?)?;
    let payload = match kind {
        b"VP8L" => return Some(()),
        b"VP8 " => payload,
        b"ALPH" => {
            let (kind, payload, _) = chunk(rest)?;
            (kind == b"VP8 ").then_some(payload)?
        }
        _ => return None,
    };
    (vp8_size(payload)? == (width, height)).then_some(())
}

/// A WebP's container, its EXIF chunk, and the size its header declares,
/// which a lone lossless frame leaves to the decoder.
type WebP<'a> = (&'a [u8], Option<&'a [u8]>, Option<(u32, u32)>);

fn webp(bytes: &[u8]) -> Option<WebP<'_>> {
    let length = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
    let container = bytes.get(..8usize.checked_add(length)?)?;
    let mut chunks = container.get(12..)?;
    let (kind, header, _) = chunk(chunks)?;
    let (canvas, animated) = if kind == b"VP8X" {
        let width = plus_one(header.get(4..7)?);
        let height = plus_one(header.get(7..10)?);
        (Some((width, height)), header[0] & 2 != 0)
    } else {
        (None, false)
    };

    // image-webp indexes declared offsets before confirming their bytes
    // exist. Keep its reader inside the RIFF container and borrow EXIF only
    // from a real top-level chunk, independent of the decoder's index.
    let (mut exif, mut vp8, mut frame) = (None, None, None);
    while !chunks.is_empty() {
        let (kind, payload, rest) = chunk(chunks)?;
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
    // The lossy decoder allocates YUV using the VP8 header before checking
    // the dimensions against the container. Only the first frame is decoded.
    let mut size = canvas;
    if animated {
        check_first_frame(frame?)?;
    } else if let Some(payload) = vp8 {
        let frame = vp8_size(payload)?;
        if canvas.is_some_and(|canvas| canvas != frame) {
            return None;
        }
        size = Some(frame);
    }
    Some((container, canvas.and(exif), size))
}

type EmbeddedPng<'a> = (&'a [u8], (u32, u32));

fn ico_png(bytes: &[u8]) -> Option<Option<EmbeddedPng<'_>>> {
    let count = u16::from_le_bytes(bytes.get(4..6)?.try_into().ok()?) as usize;
    let directory = bytes.get(6..6 + count * 16)?;
    let dimension = |value| if value == 0 { 256 } else { u32::from(value) };
    let depth = |entry: &[u8]| u16::from_le_bytes([entry[6], entry[7]]);
    let score = |entry: &[u8]| (depth(entry), dimension(entry[0]) * dimension(entry[1]));
    // image 0.25.10 starts with the last entry and replaces it only on
    // strictly greater scores when visiting the earlier entries in order.
    let mut entries = directory.chunks_exact(16);
    let mut selected = entries.next_back()?;
    for entry in std::iter::once(selected).chain(entries) {
        if u16::from_le_bytes([entry[4], entry[5]]) > 256 || depth(entry) > 256 {
            return None;
        }
        if score(entry) > score(selected) {
            selected = entry;
        }
    }
    let length = u32::from_le_bytes(selected[8..12].try_into().ok()?) as usize;
    if length < 8 {
        return None;
    }
    let start = u32::from_le_bytes(selected[12..16].try_into().ok()?) as usize;
    let embedded = bytes.get(start..start.checked_add(length)?)?;
    // Leave DIBs to the ICO decoder for its transparency-mask handling.
    // Construct embedded PNG directly, because the ICO wrapper never
    // passes limits to its PNG constructor.
    Some(
        embedded
            .starts_with(b"\x89PNG\r\n\x1a\n")
            .then_some((embedded, (dimension(selected[0]), dimension(selected[1])))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn append_chunk(container: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        container.extend(kind);
        container.extend((data.len() as u32).to_le_bytes());
        container.extend(data);
        if !data.len().is_multiple_of(2) {
            container.push(0);
        }
        let length = (container.len() - 8) as u32;
        container[4..8].copy_from_slice(&length.to_le_bytes());
    }

    #[test]
    fn webp_uses_borrowed_exif_and_refuses_incomplete_chunks() {
        let mut lossless = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut lossless)
            .encode(&[0, 1, 2, 3, 4, 5], 2, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        let mut container = b"RIFF\0\0\0\0WEBP".to_vec();
        append_chunk(&mut container, b"VP8X", &[8, 0, 0, 0, 1, 0, 0, 0, 0, 0]);
        let (fourcc, payload, _) = chunk(&lossless[12..]).unwrap();
        assert_eq!(fourcc, b"VP8L");
        append_chunk(&mut container, b"VP8L", payload);
        let exif = b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        append_chunk(&mut container, b"EXIF", exif);

        let (decoder, orientation) = super::decoder(&container).unwrap();
        assert_eq!(decoder.dimensions(), (2, 1));
        assert_eq!(orientation, Some(Orientation::Rotate90));
        drop(decoder);

        // Keep the real container size but claim the EXIF continues past it.
        let exif_length = container.len() - exif.len() - 4;
        container[exif_length..exif_length + 4].copy_from_slice(&100u32.to_le_bytes());
        assert!(super::decoder(&container).is_err());
    }

    #[test]
    fn lossy_webp_keyframe_must_match_still_canvas_or_first_animation_frame() {
        let vp8 = [0, 0, 0, 0x9d, 0x01, 0x2a, 2, 0, 1, 0];
        let mut still = b"RIFF\0\0\0\0WEBP".to_vec();
        append_chunk(&mut still, b"VP8X", &[0; 10]);
        append_chunk(&mut still, b"VP8 ", &vp8);
        assert!(webp(&still).is_none());
        assert!(super::decoder(&still).is_err());

        let mut animated = b"RIFF\0\0\0\0WEBP".to_vec();
        append_chunk(&mut animated, b"VP8X", &[2, 0, 0, 0, 1, 0, 0, 0, 0, 0]);
        append_chunk(&mut animated, b"ANIM", &[0; 6]);
        let mut frame = vec![0; 16];
        frame.extend(b"VP8 ");
        frame.extend((vp8.len() as u32).to_le_bytes());
        frame.extend(vp8);
        append_chunk(&mut animated, b"ANMF", &frame);
        assert!(webp(&animated).is_none());
        assert!(super::decoder(&animated).is_err());
    }
}
