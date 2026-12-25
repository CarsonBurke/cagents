//! Copying a decoded image to the clipboard as PNG, shared by the
//! application's chat images and file panes and the standalone editor's file
//! panes.
//!
//! Encoding is the slow part: call [`encode_rgba`] and [`encode_tiles`] off
//! the UI thread, and hand only the finished [`Png`] to the clipboard.

use std::borrow::Cow;
use std::io::Write as _;
use std::sync::Arc;

use cosmic::iced::clipboard::mime::AsMimeTypes;
use cosmic::iced::keyboard;
use cosmic::iced::runtime::clipboard::WriteError;
use cosmic::iced::widget::image::Handle;

use crate::image_surface::TiledImage;

/// The one type a copied image is offered as.
pub const PNG: &str = "image/png";

/// Why Copy image cannot work here; see [`supported`].
#[cfg(not(target_os = "macos"))]
pub const UNSUPPORTED: &str =
    "Copying image data needs a Wayland session: the X11 clipboard here accepts only text.";
#[cfg(target_os = "macos")]
pub const UNSUPPORTED: &str = "Copying an image to the clipboard doesn't work on macOS yet.";

/// Encoded PNG offered to the clipboard, shared rather than copied as it moves
/// through messages. Each paste request receives its own copy on the clipboard
/// worker thread.
#[derive(Clone)]
pub struct Png(Arc<[u8]>);

impl Png {
    /// The encoded file.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for Png {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Png({} bytes)", self.0.len())
    }
}

impl AsMimeTypes for Png {
    fn available(&self) -> Cow<'static, [String]> {
        Cow::Owned(vec![PNG.to_owned()])
    }

    fn as_bytes(&self, mime_type: &str) -> Option<Cow<'static, [u8]>> {
        (mime_type == PNG).then(|| Cow::Owned(self.0.to_vec()))
    }
}

/// The pinned X11 and macOS clipboard backends accept only text, so an image
/// is not encoded for them. An unknown backend (tests, before the first
/// window) is treated as capable.
#[must_use]
pub fn supported() -> bool {
    use cosmic::app::cosmic::WindowingSystem;
    !matches!(
        cosmic::app::cosmic::windowing_system(),
        Some(WindowingSystem::Xlib | WindowingSystem::Xcb | WindowingSystem::AppKit)
    )
}

/// What to tell the reader when `what`, an image or text, didn't reach the
/// clipboard.
#[must_use]
pub fn not_copied(what: &str, error: WriteError) -> String {
    match error {
        WriteError::Unfocused => {
            format!("The {what} wasn't copied because this window lost focus first. Copy it again.")
        }
        WriteError::Refused => {
            format!("The {what} wasn't copied: the system clipboard didn't take it. Copy it again.")
        }
    }
}

/// Whether `event` presses the copy chord, the primary modifier alone with C
/// wherever the layout puts it, and if so whether it repeats a held press,
/// which copies nothing again.
#[must_use]
pub fn copy_press(event: &keyboard::Event) -> Option<bool> {
    let keyboard::Event::KeyPressed {
        key: key @ keyboard::Key::Character(_),
        physical_key,
        modifiers,
        repeat,
        ..
    } = event
    else {
        return None;
    };
    (cagents::settings::primary_alone(modifiers.control(), modifiers.alt(), modifiers.logo())
        && !modifiers.shift()
        && crate::interaction::latin_key(key, *physical_key) == Some('c'))
    .then_some(*repeat)
}

const INCOMPLETE: &str = "The image's decoded pixels are incomplete.";
const NO_PIXELS: &str = "The image has no decoded pixels to copy.";

fn failed(error: impl std::fmt::Display) -> String {
    format!("Could not encode the image as PNG: {error}")
}

/// A PNG writer for a `width` × `height` straight-alpha RGBA picture, fast
/// rather than small: what is pasted is usually saved or sent on again.
fn writer(out: &mut Vec<u8>, width: u32, height: u32) -> Result<png::Writer<&mut Vec<u8>>, String> {
    let mut encoder = png::Encoder::new(out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_compression(png::Compression::Fast);
    encoder.write_header().map_err(failed)
}

/// `handle`'s pixels as PNG, when it holds decoded RGBA.
pub fn encode_handle(handle: &Handle) -> Result<Png, String> {
    let Handle::Rgba {
        width,
        height,
        pixels,
        ..
    } = handle
    else {
        return Err(NO_PIXELS.into());
    };
    encode_rgba(*width, *height, pixels)
}

/// A `width` × `height` straight-alpha RGBA buffer as PNG.
pub fn encode_rgba(width: u32, height: u32, pixels: &[u8]) -> Result<Png, String> {
    if width == 0 || pixels.len() != width as usize * height as usize * 4 {
        return Err(INCOMPLETE.into());
    }
    let mut out = Vec::new();
    let mut writer = writer(&mut out, width, height)?;
    writer.write_image_data(pixels).map_err(failed)?;
    writer.finish().map_err(failed)?;
    Ok(Png(out.into()))
}

/// A tiled picture as PNG. One tile is encoded as it is; more are streamed a
/// row at a time across them, so a picture too large for one texture is
/// never joined into a second copy of its pixels.
pub fn encode_tiles(image: &TiledImage) -> Result<Png, String> {
    if let [tile] = &*image.tiles
        && (tile.x, tile.y, tile.width, tile.height) == (0, 0, image.width, image.height)
    {
        return encode_handle(&tile.handle);
    }
    let mut tiles: Vec<_> = image.tiles.iter().collect();
    tiles.sort_unstable_by_key(|tile| (tile.y, tile.x));
    // Bands of equally tall tiles, each as wide as the picture and starting
    // where the one above ends: anything else would cut the stream short or
    // run it over.
    let mut bands: Vec<(u32, Vec<(usize, &[u8])>)> = Vec::new();
    let (mut left, mut bottom) = (image.width, 0);
    for tile in tiles {
        let Handle::Rgba { pixels, .. } = &tile.handle else {
            return Err(NO_PIXELS.into());
        };
        let row = tile.width as usize * 4;
        if row == 0 || pixels.len() != row * tile.height as usize {
            return Err(INCOMPLETE.into());
        }
        if tile.x == 0 && left == image.width && tile.y == bottom {
            bands.push((tile.height, Vec::new()));
            (left, bottom) = (0, bottom + tile.height);
        }
        match bands.last_mut() {
            Some((height, band))
                if tile.x == left && tile.height == *height && tile.y + tile.height == bottom =>
            {
                band.push((row, pixels));
                left += tile.width;
            }
            _ => return Err(INCOMPLETE.into()),
        }
    }
    if left != image.width || bottom != image.height {
        return Err(INCOMPLETE.into());
    }
    let mut out = Vec::new();
    let mut writer = writer(&mut out, image.width, image.height)?;
    // A whole row of the picture per write, rather than the 4 KiB default.
    let mut stream = writer
        .stream_writer_with_size(image.width as usize * 4 + 1)
        .map_err(failed)?;
    for (height, band) in &bands {
        for line in 0..*height as usize {
            for (row, pixels) in band {
                stream
                    .write_all(&pixels[line * row..(line + 1) * row])
                    .map_err(failed)?;
            }
        }
    }
    stream.finish().map_err(failed)?;
    writer.finish().map_err(failed)?;
    Ok(Png(out.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_surface::TileHandle;

    fn decode(png: &Png) -> image::RgbaImage {
        assert_eq!(png.available().as_ref(), [PNG]);
        assert!(png.as_bytes("text/plain").is_none());
        image::load_from_memory_with_format(&png.as_bytes(PNG).unwrap(), image::ImageFormat::Png)
            .unwrap()
            .into_rgba8()
    }

    #[test]
    fn pixels_are_encoded_losslessly() {
        let pixels = vec![
            255, 0, 0, 255, 0, 255, 0, 128, //
            0, 0, 255, 0, 10, 20, 30, 255, //
            1, 2, 3, 4, 250, 251, 252, 253,
        ];
        let decoded = decode(&encode_handle(&Handle::from_rgba(2, 3, pixels.clone())).unwrap());
        assert_eq!(decoded.dimensions(), (2, 3));
        assert_eq!(decoded.into_raw(), pixels, "alpha and colour survive");
        assert!(encode_rgba(2, 3, &pixels[4..]).is_err());
        let error = encode_handle(&Handle::from_path("/no/pixels.png")).unwrap_err();
        assert!(error.contains("no decoded pixels"), "{error}");
    }

    /// A picture larger than one texture is copied whole, its tiles streamed
    /// in place in whatever order they are kept.
    #[test]
    fn tiles_are_encoded_as_the_one_picture_they_cover() {
        let (width, height) = (5u32, 3u32);
        let pixels: Vec<u8> = (0..width * height * 4).map(|byte| byte as u8).collect();
        let tile = |x: u32, y: u32, w: u32, h: u32| {
            let mut rgba = Vec::new();
            for row in y..y + h {
                let start = ((row * width + x) * 4) as usize;
                rgba.extend_from_slice(&pixels[start..start + (w * 4) as usize]);
            }
            TileHandle {
                x,
                y,
                width: w,
                height: h,
                handle: Handle::from_rgba(w, h, rgba),
            }
        };
        let image = |tiles: Vec<TileHandle>| TiledImage {
            width,
            height,
            has_transparency: true,
            tiles: tiles.into(),
        };
        let whole = image(vec![
            tile(3, 2, 2, 1),
            tile(0, 0, 3, 2),
            tile(3, 0, 2, 2),
            tile(0, 2, 3, 1),
        ]);
        let decoded = decode(&encode_tiles(&whole).unwrap());
        assert_eq!(decoded.dimensions(), (width, height));
        assert_eq!(decoded.into_raw(), pixels);
        let one = image(vec![tile(0, 0, 5, 3)]);
        assert_eq!(decode(&encode_tiles(&one).unwrap()).into_raw(), pixels);

        for broken in [
            // A tile missing.
            vec![tile(0, 0, 3, 2), tile(3, 0, 2, 2), tile(0, 2, 3, 1)],
            // Unequal heights in one band.
            vec![tile(0, 0, 3, 2), tile(3, 0, 2, 3), tile(0, 2, 3, 1)],
            // Overlapping.
            vec![tile(0, 0, 3, 3), tile(2, 0, 3, 3)],
            // Nothing at all.
            vec![],
        ] {
            let error = encode_tiles(&image(broken)).unwrap_err();
            assert!(error.contains("incomplete"), "{error}");
        }
    }

    #[test]
    fn the_copy_chord_is_the_primary_modifier_with_c() {
        use keyboard::{Event, Key, Location, Modifiers, key};
        let primary = if cfg!(target_os = "macos") {
            Modifiers::LOGO
        } else {
            Modifiers::CTRL
        };
        let press = |text: &str, modifiers: Modifiers, repeat: bool| Event::KeyPressed {
            key: Key::Character(text.into()),
            modified_key: Key::Character(text.into()),
            physical_key: key::Physical::Code(key::Code::KeyC),
            location: Location::Standard,
            modifiers,
            text: None,
            repeat,
        };
        assert_eq!(copy_press(&press("c", primary, false)), Some(false));
        assert_eq!(copy_press(&press("c", primary, true)), Some(true));
        assert_eq!(copy_press(&press("c", Modifiers::empty(), false)), None);
        assert_eq!(
            copy_press(&press("C", primary | Modifiers::SHIFT, false)),
            None
        );
    }
}
