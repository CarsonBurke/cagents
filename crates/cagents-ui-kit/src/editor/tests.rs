use std::os::unix::fs::{PermissionsExt, symlink};

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "asserts POSIX ACL semantics, where the ACL mask is the group mode; Darwin ACLs leave the mode alone"
)]
fn editor_copy_preserves_access_acl_and_removes_unwanted_inheritance() {
    use crate::fs_safety::acl_fixture::{
        access_acl, restrictive_access_acl, set_default_acl, set_test_access_acl,
    };
    use std::{
        fs::{self, File},
        path::Path,
    };

    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("restricted"), b"private contents").unwrap();
    fs::write(directory.path().join("plain"), b"plain contents").unwrap();
    let restricted = File::open(directory.path().join("restricted")).unwrap();
    let acl = restrictive_access_acl();
    if !set_test_access_acl(&restricted, &acl) {
        return;
    }
    assert_eq!(
        restricted.metadata().unwrap().permissions().mode() & 0o777,
        0o640
    );
    fs::create_dir(directory.path().join("copies")).unwrap();
    let parent = File::open(directory.path().join("copies")).unwrap();
    set_default_acl(&parent, &acl);
    let plain = File::open(directory.path().join("plain")).unwrap();
    plain
        .set_permissions(fs::Permissions::from_mode(0o640))
        .unwrap();

    for name in ["restricted", "plain"] {
        super::copy_file(
            directory.path(),
            Path::new(name),
            &Path::new("copies").join(name),
        )
        .unwrap();
    }
    let restricted_copy = File::open(directory.path().join("copies/restricted")).unwrap();
    let plain_copy = File::open(directory.path().join("copies/plain")).unwrap();
    assert_eq!(access_acl(&restricted_copy), Some(acl));
    assert_eq!(access_acl(&plain_copy), None);
    assert_eq!(
        plain_copy.metadata().unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(
        fs::read(directory.path().join("restricted")).unwrap(),
        b"private contents"
    );
    assert_eq!(
        fs::read(directory.path().join("copies/restricted")).unwrap(),
        b"private contents"
    );
}

use tempfile::tempdir;

use super::*;
use std::io::Cursor;

#[test]
fn raster_file_load_preserves_pixels_without_creating_editable_text() {
    let root = tempdir().unwrap();
    let path = root.path().join("opaque.dat");
    let image = image::RgbaImage::from_pixel(2, 1, image::Rgba([31, 127, 220, 128]));
    image
        .save_with_format(&path, image::ImageFormat::Png)
        .unwrap();
    let original = fs::read(&path).unwrap();
    let FileContent::Image {
        width,
        height,
        has_transparency,
        tiles,
        ..
    } = content(root.path(), "opaque.dat")
    else {
        panic!("image magic must win over the filename extension");
    };
    assert_eq!((width, height), (2, 1));
    assert!(has_transparency);
    assert_eq!(tiles.len(), 1);
    assert_eq!(&*tiles[0].rgba, &[31, 127, 220, 128, 31, 127, 220, 128]);
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn image_headers_cannot_bypass_pixel_or_file_limits() {
    let root = tempdir().unwrap();
    let path = root.path().join("wide.png");
    image::RgbaImage::new(MAX_IMAGE_SIDE + 1, 1)
        .save_with_format(&path, image::ImageFormat::Png)
        .unwrap();
    let wide = content(root.path(), "wide.png");
    let FileContent::ReadOnly(ReadOnlyReason::Image(message)) = wide else {
        panic!("over-side PNG must be refused as an image, got {wide:?}");
    };
    assert!(
        message.contains(&MAX_IMAGE_SIDE.to_string()),
        "refusal should explain the dimension limit clearly: {message}"
    );
    let file = File::create(root.path().join("huge.png")).unwrap();
    file.set_len(MAX_EDITABLE_FILE_BYTES + 1).unwrap();
    assert!(matches!(
        content(root.path(), "huge.png"),
        FileContent::ReadOnly(ReadOnlyReason::Oversize { .. })
    ));
    // A name alone does not make text an image; see
    // `a_file_that_claims_to_be_an_image_but_does_not_decode`.
    fs::write(root.path().join("broken.png"), b"not a valid image").unwrap();
    assert_eq!(
        content(root.path(), "broken.png"),
        editable("not a valid image", false)
    );
}

/// Several signatures `image::guess_format` knows are printable ASCII,
/// two of them only two bytes long, so they also begin ordinary prose.
/// Content alone is not evidence of an image when it reads as text and
/// the name does not say image.
#[test]
fn text_that_begins_like_an_image_signature_opens_as_text() {
    let root = tempdir().unwrap();
    for (name, text, markdown) in [
        ("ranking.md", "BM25 ranking beats TF-IDF here.\n", true),
        ("notes.txt", "P1: ship the fix\nP2: write tests\n", false),
        ("plan", "P3 is blocked on review\n", false),
        ("todo.txt", "P7 first, then P4\n", false),
        ("textures.txt", "DDS files hold GPU textures.\n", false),
        ("formats.txt", "qoif is the QOI magic.\n", false),
        ("farbfeld.txt", "farbfeld is a lossless format.\n", false),
        ("radiance.txt", "#?RADIANCE starts an HDR file.\n", false),
        ("history.txt", "GIF89a added animation.\n", false),
        // A plain-text bitmap is still text to a reader who did not name
        // it as an image, whether or not this build can decode it.
        ("sample.txt", "P1\n2 2\n0 1\n1 0\n", false),
    ] {
        fs::write(root.path().join(name), text).unwrap();
        assert_eq!(
            content(root.path(), name),
            editable(text, markdown),
            "{name} must open as editable text"
        );
    }
}

/// Text-first classification must not cost a real image that carries one
/// of those printable signatures: its bytes are not text, so the content
/// decides whatever the name says.
#[test]
fn a_real_image_with_a_printable_signature_still_renders() {
    let root = tempdir().unwrap();
    let image = image::RgbImage::from_fn(2, 1, |x, _| {
        if x == 0 {
            image::Rgb([200, 10, 30])
        } else {
            image::Rgb([5, 90, 250])
        }
    });
    let mut bmp = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut bmp), image::ImageFormat::Bmp)
        .unwrap();
    assert!(bmp.starts_with(b"BM"));
    for name in ["pixels.bmp", "pixels.dat", "pixels"] {
        fs::write(root.path().join(name), &bmp).unwrap();
        let FileContent::Image {
            width,
            height,
            tiles,
            ..
        } = content(root.path(), name)
        else {
            panic!("{name} must render as an image");
        };
        assert_eq!((width, height), (2, 1));
        assert_eq!(tiles.len(), 1);
        assert_eq!(&*tiles[0].rgba, &[200, 10, 30, 255, 5, 90, 250, 255]);
    }
}

/// A file whose name or signature says image but that does not decode
/// opens as text when it is text, and otherwise says why it is not a
/// usable image rather than calling it binary data.
#[test]
fn a_file_that_claims_to_be_an_image_but_does_not_decode() {
    let root = tempdir().unwrap();
    // Text named as an image: a Git LFS pointer, a saved error page, and
    // a printable signature under its own extension.
    for (name, text) in [
        (
            "logo.png",
            "version https://git-lfs.github.com/spec/v1\n\
                 oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n\
                 size 12345\n",
        ),
        ("photo.jpg", "<!DOCTYPE html><title>404 Not Found</title>\n"),
        ("weak.bmp", "BM25 ranking\n"),
    ] {
        fs::write(root.path().join(name), text).unwrap();
        assert_eq!(
            content(root.path(), name),
            editable(text, false),
            "{name} must open as editable text"
        );
    }

    let mut png = Vec::new();
    image::RgbaImage::from_pixel(8, 8, image::Rgba([1, 2, 3, 4]))
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let truncated = &png[..png.len() / 2];
    let mut invalid = b"\x89PNG\r\n\x1a\n".to_vec();
    invalid.extend_from_slice(b"\xff\xfe no NUL here");
    let mut wide = Vec::new();
    image::RgbaImage::new(MAX_IMAGE_SIDE + 1, 1)
        .write_to(&mut Cursor::new(&mut wide), image::ImageFormat::Png)
        .unwrap();
    // Bytes that are not text, under any name, with a strong signature:
    // the signature is the evidence, so the decoder's reason is the
    // answer.
    for (name, bytes) in [
        ("screenshot", truncated),
        ("screenshot.png", truncated),
        ("screenshot.bin", truncated),
        ("payload", invalid.as_slice()),
        ("wide", wide.as_slice()),
    ] {
        fs::write(root.path().join(name), bytes).unwrap();
        let content = content(root.path(), name);
        assert!(
            matches!(content, FileContent::ReadOnly(ReadOnlyReason::Image(_))),
            "{name} must be refused as an image, not as {content:?}"
        );
    }
}

/// A weak signature counts only beside a name that says image, so a file
/// in another encoding that happens to begin like one is refused for
/// what its bytes are.
#[test]
fn a_weak_signature_without_an_image_name_is_not_evidence() {
    let root = tempdir().unwrap();
    for (name, bytes, reason) in [
        (
            "notes.txt",
            &b"BM25 r\xe9sum\xe9\n"[..],
            ReadOnlyReason::InvalidUtf8,
        ),
        (
            "plan",
            b"P3 caf\xe9 opens at nine\n",
            ReadOnlyReason::InvalidUtf8,
        ),
        (
            "blob",
            b"BM\0\0\x01\x02 not a bitmap",
            ReadOnlyReason::Binary,
        ),
        ("frames", b"P6\0\x01 not a pixmap", ReadOnlyReason::Binary),
    ] {
        fs::write(root.path().join(name), bytes).unwrap();
        assert_eq!(
            content(root.path(), name),
            FileContent::ReadOnly(reason),
            "{name}"
        );
    }
    // Named as an image, the same bytes get the decoder's reason.
    fs::write(root.path().join("notes.bmp"), b"BM25 r\xe9sum\xe9\n").unwrap();
    assert!(matches!(
        content(root.path(), "notes.bmp"),
        FileContent::ReadOnly(ReadOnlyReason::Image(_))
    ));
}

#[test]
fn svg_styles_and_internal_references_render_with_straight_alpha() {
    let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2">
            <style>.color { fill: #ff0000; fill-opacity: 0.5; }</style>
            <defs><rect id="square" class="color" width="2" height="2"/></defs>
            <use href="#square"/>
        </svg>"##;
    let FileContent::Image {
        width,
        height,
        has_transparency,
        tiles,
        ..
    } = decode_svg(svg).unwrap()
    else {
        panic!("safe vector SVG should render");
    };
    assert_eq!((width, height), (2, 2));
    assert!(has_transparency);
    assert_eq!(tiles.len(), 1);
    assert_eq!(&tiles[0].rgba[..4], &[255, 0, 0, 128]);
}

/// A PDF header and nothing else.
///
/// What `load_file` does with a document is pick its size limit and hand
/// its name to a helper process, so the bytes after the header never
/// matter on this side. What a rendered page looks like is tested in
/// `document_render` against the code the helper runs, because the lib
/// test harness is not one of the binaries that answers the render flag:
/// here, every document render fails, which is the other half of the
/// contract and worth pinning too.
fn document_header(padding: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(padding + 11);
    // A comment is ignored by a PDF parser, so the padding changes the
    // file's size without making it a different document.
    bytes.extend_from_slice(b"%PDF-1.7\n%");
    bytes.extend(std::iter::repeat_n(b'p', padding));
    bytes.push(b'\n');
    bytes
}

#[test]
fn a_pdf_header_decides_the_document_path_and_a_failed_render_is_never_text() {
    let root = tempdir().unwrap();
    // Deliberately not named `.pdf`: the header decides.
    fs::write(root.path().join("report"), document_header(0)).unwrap();
    assert!(
        matches!(
            content(root.path(), "report"),
            FileContent::ReadOnly(ReadOnlyReason::Document(_))
        ),
        "a document whose page cannot be produced is read-only for a document reason"
    );
    // The header decides in both directions: a text file that happens to
    // be named like a document stays editable.
    fs::write(root.path().join("notes.pdf"), "not a document at all\n").unwrap();
    assert!(matches!(
        content(root.path(), "notes.pdf"),
        FileContent::Editable { .. }
    ));
}

/// A real document is far larger than any text file worth editing, so the
/// editable-text limit must not be what decides whether it opens, and a
/// refusal has to carry which limit it applied: the two differ by a
/// factor of twenty-four, and the reader is shown the sentence built from
/// this.
#[test]
fn the_size_limit_and_the_refusal_both_follow_the_kind_of_file() {
    let root = tempdir().unwrap();
    fs::write(
        root.path().join("big.pdf"),
        document_header(MAX_EDITABLE_FILE_BYTES as usize + 1),
    )
    .unwrap();
    assert!(
        matches!(
            content(root.path(), "big.pdf"),
            FileContent::ReadOnly(ReadOnlyReason::Document(_))
        ),
        "a document must be held to the document limit, not the text limit"
    );
    let huge = File::create(root.path().join("huge.pdf")).unwrap();
    (&huge).write_all(b"%PDF-1.7\n").unwrap();
    huge.set_len(MAX_DOCUMENT_BYTES + 1).unwrap();
    assert!(matches!(
        content(root.path(), "huge.pdf"),
        FileContent::ReadOnly(ReadOnlyReason::Oversize {
            limit: MAX_DOCUMENT_BYTES,
            kind: OversizeKind::Document,
            ..
        })
    ));
    // A text file that size is still refused, because the larger bound
    // belongs to documents and images alone.
    fs::write(
        root.path().join("big.txt"),
        "x".repeat(MAX_EDITABLE_FILE_BYTES as usize + 1),
    )
    .unwrap();
    assert!(matches!(
        content(root.path(), "big.txt"),
        FileContent::ReadOnly(ReadOnlyReason::Oversize {
            limit: MAX_EDITABLE_FILE_BYTES,
            kind: OversizeKind::Editable,
            ..
        })
    ));
}

#[test]
fn tall_full_page_screenshot_and_panoramas_decode_into_gpu_safe_tiles() {
    let root = tempdir().unwrap();

    // 1440 × 6000 full-page screenshot (vertical strip tiling: 1 × 3 tiles)
    let mut tall = image::RgbaImage::from_pixel(1440, 6000, image::Rgba([24, 32, 48, 255]));
    tall.put_pixel(10, 0, image::Rgba([255, 0, 0, 255]));
    tall.put_pixel(10, IMAGE_TILE_SIZE, image::Rgba([0, 255, 0, 255]));
    tall.put_pixel(10, IMAGE_TILE_SIZE * 2, image::Rgba([0, 0, 255, 255]));
    tall.save_with_format(root.path().join("index1440.png"), image::ImageFormat::Png)
        .unwrap();

    let FileContent::Image {
        width,
        height,
        file_bytes,
        has_transparency,
        tiles,
    } = content(root.path(), "index1440.png")
    else {
        panic!("tall 1440x6000 PNG must decode cleanly");
    };
    assert_eq!((width, height), (1440, 6000));
    assert!(file_bytes > 0);
    assert!(!has_transparency);
    assert_eq!(tiles.len(), 3);
    assert!(
        tiles
            .iter()
            .all(|t| t.width <= IMAGE_TILE_SIZE && t.height <= IMAGE_TILE_SIZE)
    );
    assert_eq!((tiles[0].x, tiles[0].y, tiles[0].height), (0, 0, 2048));
    assert_eq!((tiles[1].x, tiles[1].y, tiles[1].height), (0, 2048, 2048));
    assert_eq!((tiles[2].x, tiles[2].y, tiles[2].height), (0, 4096, 1904));
    // Verify exact pixels at the top of each tile boundary.
    assert_eq!(&tiles[0].rgba[10 * 4..10 * 4 + 4], &[255, 0, 0, 255]);
    assert_eq!(&tiles[1].rgba[10 * 4..10 * 4 + 4], &[0, 255, 0, 255]);
    assert_eq!(&tiles[2].rgba[10 * 4..10 * 4 + 4], &[0, 0, 255, 255]);
    assert_eq!(ImageZoom::default_for(width, height), ImageZoom::FitWidth);

    // Multi-column panorama/photo (4500 × 2500 -> 3 × 2 = 6 tiles)
    let mut wide = image::RgbaImage::from_pixel(4500, 2500, image::Rgba([10, 20, 30, 255]));
    wide.put_pixel(4499, 2499, image::Rgba([12, 34, 56, 255]));
    wide.save_with_format(root.path().join("panorama.png"), image::ImageFormat::Png)
        .unwrap();
    let FileContent::Image {
        width,
        height,
        tiles,
        ..
    } = content(root.path(), "panorama.png")
    else {
        panic!("4500x2500 PNG must decode cleanly");
    };
    assert_eq!((width, height), (4500, 2500));
    assert_eq!(tiles.len(), 6);
    assert!(
        tiles
            .iter()
            .all(|t| t.width <= IMAGE_TILE_SIZE && t.height <= IMAGE_TILE_SIZE)
    );
    let last = tiles.last().unwrap();
    assert_eq!(
        (last.x, last.y, last.width, last.height),
        (4096, 2048, 404, 452)
    );
    let last_px =
        ((last.height - 1) as usize * last.width as usize + (last.width - 1) as usize) * 4;
    assert_eq!(&last.rgba[last_px..last_px + 4], &[12, 34, 56, 255]);
    assert_eq!(ImageZoom::default_for(width, height), ImageZoom::Fit);
}

#[test]
fn images_use_dedicated_file_size_limit_and_never_enter_text_buffers_over_8mib() {
    let root = tempdir().unwrap();

    // A valid PNG larger than MAX_EDITABLE_FILE_BYTES (padded with a
    // benign ancillary PNG chunk) loads cleanly under MAX_IMAGE_FILE_BYTES.
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(4, 4, image::Rgba([90, 120, 150, 255]))
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    // Insert a harmless PNG tEXt-like custom chunk (lowercase private
    // ancillary chunk `tESt`) right before IEND so the PNG exceeds 8 MiB.
    let iend_offset = png.len() - 12;
    let pad_len = (MAX_EDITABLE_FILE_BYTES as usize) + 1024;
    let mut big_png = Vec::with_capacity(png.len() + pad_len + 12);
    big_png.extend_from_slice(&png[..iend_offset]);
    big_png.extend_from_slice(&(pad_len as u32).to_be_bytes());
    big_png.extend_from_slice(b"tESt");
    big_png.extend(std::iter::repeat_n(b'a', pad_len));
    big_png.extend_from_slice(&0u32.to_be_bytes()); // ancillary chunk CRC ignored by decoder
    big_png.extend_from_slice(&png[iend_offset..]);
    assert!(big_png.len() as u64 > MAX_EDITABLE_FILE_BYTES);
    fs::write(root.path().join("photo.png"), &big_png).unwrap();
    let loaded = content(root.path(), "photo.png");
    assert!(
        matches!(
            loaded,
            FileContent::Image {
                width: 4,
                height: 4,
                ..
            }
        ),
        "valid >8 MiB PNG must load under MAX_IMAGE_FILE_BYTES, got {loaded:?}"
    );

    // A PNG file exceeding MAX_IMAGE_FILE_BYTES is refused as OversizeKind::Image.
    let huge = File::create(root.path().join("massive.png")).unwrap();
    (&huge).write_all(b"\x89PNG\r\n\x1a\n").unwrap();
    huge.set_len(MAX_IMAGE_FILE_BYTES + 1).unwrap();
    assert!(matches!(
        content(root.path(), "massive.png"),
        FileContent::ReadOnly(ReadOnlyReason::Oversize {
            limit: MAX_IMAGE_FILE_BYTES,
            kind: OversizeKind::Image,
            ..
        })
    ));

    // A >8 MiB UTF-8 text file starting with a printable image signature
    // ("GIF89a") must never become an editable text buffer.
    let mut fake_gif = b"GIF89a".to_vec();
    fake_gif.extend(std::iter::repeat_n(
        b'x',
        MAX_EDITABLE_FILE_BYTES as usize + 64,
    ));
    fs::write(root.path().join("giant.txt"), &fake_gif).unwrap();
    assert!(
        !matches!(
            content(root.path(), "giant.txt"),
            FileContent::Editable { .. }
        ),
        ">8 MiB text starting with GIF89a must never open as Editable"
    );
}

#[test]
fn raster_decode_applies_exif_orientation() {
    let root = tempdir().unwrap();
    let mut jpeg = Vec::new();
    image::write_buffer_with_format(
        &mut Cursor::new(&mut jpeg),
        &[
            255, 0, 0, 0, 0, 255, 0, 255, 0, 255, 255, 0, 0, 255, 255, 255, 0, 255,
        ],
        2,
        3,
        image::ExtendedColorType::Rgb8,
        image::ImageFormat::Jpeg,
    )
    .unwrap();
    // Orientation 6 = Rotate90 CW -> 2x3 image becomes 3x2 upright.
    let exif = *b"Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
    let mut oriented = jpeg[..2].to_vec();
    oriented.extend_from_slice(&[0xff, 0xe1]);
    oriented.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
    oriented.extend_from_slice(&exif);
    oriented.extend_from_slice(&jpeg[2..]);
    fs::write(root.path().join("rotated.jpg"), &oriented).unwrap();

    let FileContent::Image { width, height, .. } = content(root.path(), "rotated.jpg") else {
        panic!("oriented JPEG must decode cleanly");
    };
    assert_eq!((width, height), (3, 2));
}

#[test]
fn decompression_bombs_are_rejected_from_header_with_clear_message() {
    let root = tempdir().unwrap();
    // Craft a tiny PNG file whose IHDR claims 8192 × 8193 (67.1 MP > 64 MP).
    let mut bomb = Vec::new();
    image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 255]))
        .write_to(&mut Cursor::new(&mut bomb), image::ImageFormat::Png)
        .unwrap();
    bomb[16..33].copy_from_slice(&[
        0, 0, 32, 0, 0, 0, 32, 1, 8, 6, 0, 0, 0, 0xb9, 0xf6, 0x19, 0xfc,
    ]);
    fs::write(root.path().join("bomb.png"), &bomb).unwrap();
    let loaded = content(root.path(), "bomb.png");
    let FileContent::ReadOnly(ReadOnlyReason::Image(message)) = loaded else {
        panic!("67 MP bomb must be rejected, got {loaded:?}");
    };
    assert!(
        message.contains("8192 × 8193") && message.contains("64 MP"),
        "unexpected bomb message: {message}"
    );
}

#[test]
fn svg_rejects_resource_expansion_and_oversized_render_surfaces() {
    for svg in [
        r##"<svg xmlns="http://www.w3.org/2000/svg"><defs><g id="loop"><use href="#loop"/></g></defs><use href="#loop"/></svg>"##,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="999999" height="999999"/>"#,
        r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="file:///etc/passwd"/></svg>"#,
        r#"<!DOCTYPE svg [<!ENTITY x "expanded">]><svg xmlns="http://www.w3.org/2000/svg"><text>&x;</text></svg>"#,
        r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="10" height="10" style="filter:blur(2px)"/></svg>"#,
    ] {
        assert!(
            decode_svg(svg.as_bytes()).is_err(),
            "unsafe SVG was accepted: {svg}"
        );
    }
}

/// What a reference expands to is measured on the element usvg will draw.
#[test]
fn an_svg_reference_is_measured_where_it_leads() {
    // Eight levels that each draw the next one twice: fine by themselves,
    // and too much drawn three times more.
    let bomb: String = (0..8)
        .map(|level| {
            let next = format!(r##"<use href="#b{}"/>"##, level + 1);
            format!(r#"<g id="b{level}">{next}{next}</g>"#)
        })
        .collect();
    for (holder, link) in [
        // An id in another namespace names nothing.
        (
            r##"<g x:id="a" id="b"><use href="#b0"/></g>"##,
            r##"<use href="#b"/>"##,
        ),
        // The first element of an id is the one it names.
        (
            r##"<g id="b"><use href="#b0"/></g><g id="b"/>"##,
            r##"<use href="#b"/>"##,
        ),
        // `xlink:href` is followed rather than `href`.
        ("", r##"<use href="#none" xlink:href="#b0"/>"##),
        // The id ends at the first space.
        ("", r##"<use href="#b0 "/>"##),
    ] {
        let svg = |links: usize| {
            let links = link.repeat(links);
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:x="urn:x" width="4" height="4"><defs>{bomb}<rect id="b8" width="1" height="1"/>{holder}</defs>{links}</svg>"#
            )
        };
        assert!(decode_svg(svg(0).as_bytes()).is_ok(), "{holder}{link}");
        assert!(decode_svg(svg(3).as_bytes()).is_err(), "{holder}{link}");
    }
}

/// Reading elements by recursion would overflow the stack before their depth
/// could be checked.
#[test]
fn an_svg_nested_without_end_is_refused() {
    let open = r#"<svg xmlns="http://www.w3.org/2000/svg">"#.to_owned() + &"<g>".repeat(200_000);
    assert!(decode_svg(open.as_bytes()).is_err());
    let closed = open + &"</g>".repeat(200_000) + "</svg>";
    assert!(decode_svg(closed.as_bytes()).is_err());
}

#[test]
fn an_svg_with_a_long_chain_of_clip_paths_is_refused() {
    let chain = |length: usize, clip: &dyn Fn(usize) -> String| {
        let clips: String = (0..length).map(clip).collect();
        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4">{clips}<clipPath id="c{length}"><rect width="4" height="4"/></clipPath><rect width="4" height="4" clip-path="url(#c0)"/></svg>"##
        )
    };
    let on_the_path = |index: usize| {
        format!(
            r##"<clipPath id="c{index}" clip-path="url(#c{})"><rect width="4" height="4"/></clipPath>"##,
            index + 1
        )
    };
    let on_its_shape = |index: usize| {
        format!(
            r##"<clipPath id="c{index}"><rect width="4" height="4" style="clip-path:url(#c{})"/></clipPath>"##,
            index + 1
        )
    };
    let on_a_used_shape = |index: usize| {
        format!(
            r##"<rect id="r{index}" width="4" height="4" clip-path="url(#c{})"/><clipPath id="c{index}"><use href="#r{index}"/></clipPath>"##,
            index + 1
        )
    };
    let alone = |index: usize| {
        format!(r##"<clipPath id="c{index}"><rect width="4" height="4"/></clipPath>"##)
    };
    for clip in [
        &on_the_path as &dyn Fn(usize) -> String,
        &on_its_shape,
        &on_a_used_shape,
    ] {
        assert!(decode_svg(chain(3, clip).as_bytes()).is_ok());
        assert!(decode_svg(chain(1000, clip).as_bytes()).is_err());
    }
    // Any number of clip paths that lead nowhere is fine.
    assert!(decode_svg(chain(1000, &alone).as_bytes()).is_ok());
}

#[test]
fn classifies_unsafe_file_inputs_without_partial_text() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("binary.bin"), b"hello\0world").unwrap();
    fs::write(root.path().join("invalid.txt"), [0xff, 0xfe]).unwrap();
    symlink("binary.bin", root.path().join("link.txt")).unwrap();

    assert_eq!(
        load_file(root.path(), Path::new("binary.bin"), PdfTone::Original).unwrap(),
        loaded("binary.bin", FileContent::ReadOnly(ReadOnlyReason::Binary))
    );
    assert_eq!(
        load_file(root.path(), Path::new("invalid.txt"), PdfTone::Original).unwrap(),
        loaded(
            "invalid.txt",
            FileContent::ReadOnly(ReadOnlyReason::InvalidUtf8)
        )
    );
    // A link is classified by what it leads to, and the source names that.
    assert_eq!(
        load_file(root.path(), Path::new("link.txt"), PdfTone::Original).unwrap(),
        loaded("binary.bin", FileContent::ReadOnly(ReadOnlyReason::Binary))
    );
}

/// What the file at `path` presents as, for the tests that are about the
/// bytes rather than where they came from.
fn content(root: &Path, path: &str) -> FileContent {
    load_file(root, Path::new(path), PdfTone::Original)
        .unwrap()
        .content
}

fn loaded(source: &str, content: FileContent) -> LoadedFile {
    LoadedFile {
        source: PathBuf::from(source),
        content,
    }
}

#[test]
fn extensionless_text_is_readable_and_readme_uses_markdown() {
    let root = tempfile::tempdir().unwrap();
    for (name, text, markdown) in [
        ("README", "# Heading\n", true),
        ("LICENSE", "# Literal\n", false),
        // A name that says nothing leaves it to the content.
        ("NOTES", "## Plan\n\n- **ship** it\n", true),
        ("notes.txt", "Text\n", false),
        ("flow.mmd", "flowchart LR; A-->B", false),
    ] {
        std::fs::write(root.path().join(name), text).unwrap();
        assert_eq!(
            load_file(root.path(), Path::new(name), PdfTone::Original)
                .unwrap()
                .content,
            editable(text, markdown)
        );
    }
    std::fs::write(root.path().join("binary"), b"a\0b").unwrap();
    assert_eq!(
        load_file(root.path(), Path::new("binary"), PdfTone::Original)
            .unwrap()
            .content,
        FileContent::ReadOnly(ReadOnlyReason::Binary)
    );
}

fn editable(text: &str, markdown: bool) -> FileContent {
    FileContent::Editable {
        text: text.to_owned(),
        content_hash: blake3::hash(text.as_bytes()),
        markdown,
    }
}

fn refused(link: &str, target: &str, refusal: LinkRefusal) -> LoadedFile {
    loaded(
        link,
        FileContent::ReadOnly(ReadOnlyReason::Symlink {
            target: PathBuf::from(target),
            refusal,
        }),
    )
}

#[test]
fn a_link_inside_the_worktree_opens_its_target() {
    let root = tempdir().unwrap();
    fs::create_dir_all(root.path().join("docs/guide")).unwrap();
    fs::write(root.path().join("CLAUDE.md"), "# Guidance\n").unwrap();
    fs::write(root.path().join("docs/notes.txt"), "plain\n").unwrap();
    symlink("CLAUDE.md", root.path().join("AGENTS.md")).unwrap();
    symlink("../../CLAUDE.md", root.path().join("docs/guide/AGENTS.md")).unwrap();
    symlink("./notes.txt", root.path().join("docs/README")).unwrap();
    // A link names its target as the kernel resolves it: Darwin's
    // temporary directory sits under the `/var` symlink.
    symlink(
        root.path().canonicalize().unwrap().join("docs/notes.txt"),
        root.path().join("absolute"),
    )
    .unwrap();
    symlink("AGENTS.md", root.path().join("chain")).unwrap();
    symlink("docs/guide/../notes.txt", root.path().join("round-trip")).unwrap();
    image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 4]))
        .save_with_format(root.path().join("docs/pixel.png"), image::ImageFormat::Png)
        .unwrap();
    symlink("docs/pixel.png", root.path().join("picture")).unwrap();

    let load = |path: &str| load_file(root.path(), Path::new(path), PdfTone::Original).unwrap();
    let guidance = loaded("CLAUDE.md", editable("# Guidance\n", true));
    assert_eq!(load("AGENTS.md"), guidance);
    // `..` inside the tree is unwound rather than refused.
    assert_eq!(
        load("round-trip"),
        loaded("docs/notes.txt", editable("plain\n", false))
    );
    assert!(
        matches!(
            load("picture"),
            LoadedFile { source, content: FileContent::Image { width: 1, height: 1, .. } }
                if source == Path::new("docs/pixel.png")
        ),
        "a link to an image is the image, from the image's own path"
    );
    // `..` climbs out of the link's own directory, not out of the root.
    assert_eq!(load("docs/guide/AGENTS.md"), guidance);
    // Whether the buffer is Markdown is a fact about the bytes, so it is
    // decided by the target's name rather than the link's.
    assert_eq!(
        load("docs/README"),
        loaded("docs/notes.txt", editable("plain\n", false))
    );
    // An absolute target is fine as long as it starts at the root.
    assert_eq!(
        load("absolute"),
        loaded("docs/notes.txt", editable("plain\n", false))
    );
    assert_eq!(load("chain"), guidance);

    // Saving to the source the load named edits the target and leaves
    // the link a link; saving to the link's own name is refused, which
    // is why the runtime never does it.
    let loaded = load("AGENTS.md");
    let FileContent::Editable { content_hash, .. } = loaded.content else {
        unreachable!("asserted editable above");
    };
    assert!(matches!(
        save_file(
            root.path(),
            &loaded.source,
            "# Edited\n",
            content_hash,
            false
        )
        .unwrap(),
        SaveOutcome::Saved { .. }
    ));
    assert_eq!(
        fs::read_to_string(root.path().join("CLAUDE.md")).unwrap(),
        "# Edited\n"
    );
    assert_eq!(
        fs::read_link(root.path().join("AGENTS.md")).unwrap(),
        Path::new("CLAUDE.md")
    );
    assert!(save_file(root.path(), Path::new("AGENTS.md"), "x", content_hash, true).is_err());
    assert_eq!(
        fs::read_link(root.path().join("AGENTS.md")).unwrap(),
        Path::new("CLAUDE.md")
    );
}

#[test]
fn a_link_that_cannot_be_followed_is_presented_with_the_reason() {
    let root = tempdir().unwrap();
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("secret"), "outside\n").unwrap();
    fs::create_dir(root.path().join("real")).unwrap();
    fs::write(root.path().join("real/file"), "inside\n").unwrap();
    symlink("../secret", root.path().join("climbs")).unwrap();
    symlink("real/../../secret", root.path().join("climbs-late")).unwrap();
    symlink(outside.path().join("secret"), root.path().join("absolute")).unwrap();
    symlink("real", root.path().join("linked-dir")).unwrap();
    symlink("linked-dir/file", root.path().join("through")).unwrap();
    symlink("missing", root.path().join("dangling")).unwrap();
    symlink("dangling", root.path().join("to-dangling")).unwrap();
    symlink("loop-b", root.path().join("loop-a")).unwrap();
    symlink("loop-a", root.path().join("loop-b")).unwrap();
    symlink(".", root.path().join("self-dir")).unwrap();
    symlink("real", root.path().join("directory")).unwrap();

    let load = |path: &str| load_file(root.path(), Path::new(path), PdfTone::Original).unwrap();
    for link in ["climbs", "climbs-late", "absolute"] {
        let target = fs::read_link(root.path().join(link)).unwrap();
        assert_eq!(
            load(link),
            refused(link, &target.to_string_lossy(), LinkRefusal::LeavesWorktree),
            "{link}"
        );
    }
    // A link through a linked directory is refused, not followed, because
    // resolution beneath the root never traverses one: the directory's
    // target was never checked.
    assert_eq!(
        load("through"),
        refused("through", "linked-dir/file", LinkRefusal::LeavesWorktree)
    );
    assert_eq!(
        load("dangling"),
        refused("dangling", "missing", LinkRefusal::Dangling)
    );
    // A chain is reported against the link that actually fails.
    assert_eq!(
        load("to-dangling"),
        refused("dangling", "missing", LinkRefusal::Dangling)
    );
    // The bound is even, so the loop is reported from where it started.
    assert_eq!(
        load("loop-a"),
        refused("loop-a", "loop-b", LinkRefusal::TooManyLinks)
    );
    assert_eq!(
        load("self-dir"),
        loaded(
            "self-dir",
            FileContent::ReadOnly(ReadOnlyReason::NotRegularFile)
        )
    );
    assert_eq!(
        load("directory"),
        loaded(
            "real",
            FileContent::ReadOnly(ReadOnlyReason::NotRegularFile)
        )
    );
    // Nothing outside the root was read on the way.
    assert_eq!(
        fs::read(outside.path().join("secret")).unwrap(),
        b"outside\n"
    );
}

#[test]
fn ownership_transfer_refusal_preserves_destination_and_cleans_temporary() {
    use std::os::unix::fs::MetadataExt;
    // Only metadata is consulted; the installed executable is not read or changed.
    let foreign = File::open("/usr/bin/true")
        .or_else(|_| File::open("/bin/true"))
        .unwrap();
    let source = foreign.metadata().unwrap();
    let directory = tempdir().unwrap();
    let path = directory.path().join("destination");
    fs::write(&path, "before").unwrap();
    let before = fs::metadata(&path).unwrap();
    let parent = Root::open(directory.path()).unwrap();
    let result = publish_replacement(
        &parent,
        Path::new("destination"),
        &foreign,
        b"after",
        source.permissions(),
        || Ok(()),
        fs_safety::sync_directory,
    );
    match result {
        Err(error) => {
            assert!(error.to_string().contains("file ownership"), "{error}");
            assert_eq!(fs::read(&path).unwrap(), b"before");
            let after = fs::metadata(&path).unwrap();
            assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
        }
        Ok(_) => {
            // Privileged test runners may preserve a foreign owner; that is valid.
            let after = fs::metadata(&path).unwrap();
            assert_eq!((after.uid(), after.gid()), (source.uid(), source.gid()));
            assert_eq!(fs::read(&path).unwrap(), b"after");
        }
    }
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    assert_eq!(
        (
            foreign.metadata().unwrap().uid(),
            foreign.metadata().unwrap().gid()
        ),
        (source.uid(), source.gid())
    );
}

#[test]
fn atomic_save_preserves_shared_file_ownership_and_access_mode() {
    use std::os::unix::fs::MetadataExt;
    let root = tempdir().unwrap();
    let path = root.path().join("shared.txt");
    fs::write(&path, "before\n").unwrap();
    let file = File::open(&path).unwrap();
    let Some(group) = fs_safety::acl_fixture::shared_group(&file) else {
        return;
    };
    fs::set_permissions(&path, Permissions::from_mode(0o660)).unwrap();
    let before = file.metadata().unwrap();
    let outcome = save_file(
        root.path(),
        Path::new("shared.txt"),
        "after\n",
        blake3::hash(b"before\n"),
        false,
    )
    .unwrap();
    assert!(matches!(outcome, SaveOutcome::Saved { .. }));
    let after = fs::metadata(&path).unwrap();
    assert_eq!((after.uid(), after.gid()), (before.uid(), group));
    assert_eq!(after.mode() & 0o777, before.mode() & 0o777);
    assert_eq!(fs::read(&path).unwrap(), b"after\n");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn atomic_save_preserves_mode_and_detects_external_changes() {
    let root = tempdir().unwrap();
    let path = root.path().join("notes.md");
    fs::write(&path, "before\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let expected = blake3::hash(b"before\n");

    fs::write(&path, "external\n").unwrap();
    assert!(matches!(
        save_file(
            root.path(),
            Path::new("notes.md"),
            "mine\n",
            expected,
            false
        )
        .unwrap(),
        SaveOutcome::Conflict { .. }
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "external\n");

    let outcome = save_file(root.path(), Path::new("notes.md"), "mine\n", expected, true).unwrap();
    assert!(matches!(
        outcome,
        SaveOutcome::Saved {
            durability: SaveDurability::Durable,
            ..
        }
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "mine\n");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn only_the_version_agreed_on_is_replaced() {
    let root = tempdir().unwrap();
    let path = root.path().join("notes.md");
    let link = root.path().join("link.md");
    fs::write(&path, "before\n").unwrap();
    symlink("notes.md", &link).unwrap();
    let version = || fs_safety::FileRevision::from_metadata(&fs::metadata(&path).unwrap());

    let agreed = version();
    let staged = root.path().join("staged");
    fs::write(&staged, "external\n").unwrap();
    fs::rename(&staged, &path).unwrap();
    assert!(!replace_version(&path, agreed, "mine\n").unwrap());
    assert_eq!(fs::read_to_string(&path).unwrap(), "external\n");

    assert!(replace_version(&link, version(), "mine\n").unwrap());
    assert_eq!(fs::read_to_string(&path).unwrap(), "mine\n");
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());

    let agreed = version();
    fs::remove_file(&path).unwrap();
    assert!(!replace_version(&path, agreed, "mine\n").unwrap());
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn failure_before_publication_leaves_destination_unchanged_and_removes_temporary() {
    let root = tempdir().unwrap();
    let path = root.path().join("notes.txt");
    fs::write(&path, "before\n").unwrap();
    let expected = blake3::hash(b"before\n");

    let result = save_file_with_hooks(
        root.path(),
        Path::new("notes.txt"),
        "after\n",
        expected,
        false,
        || Err(io::Error::other("injected failure before publication")),
        |_| panic!("parent sync must not run when publication was not attempted"),
    );

    assert!(matches!(
        result,
        Err(FileIoError::Io(error)) if error.contains("injected failure before publication")
    ));
    assert_eq!(fs::read_to_string(path).unwrap(), "before\n");
    assert_eq!(
        fs::read_dir(root.path()).unwrap().count(),
        1,
        "a failed save must not leave its temporary file behind"
    );
}

#[test]
fn parent_sync_failure_reports_replaced_but_unconfirmed_destination() {
    let root = tempdir().unwrap();
    let path = root.path().join("notes.txt");
    fs::write(&path, "before\n").unwrap();
    let expected = blake3::hash(b"before\n");

    let result = save_file_with_hooks(
        root.path(),
        Path::new("notes.txt"),
        "after\n",
        expected,
        false,
        || Ok(()),
        |_| Err(io::Error::other("injected parent sync failure")),
    )
    .unwrap();

    assert!(matches!(
        result,
        SaveOutcome::Saved {
            content_hash,
            durability: SaveDurability::Unconfirmed { error },
        } if content_hash == blake3::hash(b"after\n")
            && error.contains("injected parent sync failure")
    ));
    assert_eq!(fs::read_to_string(path).unwrap(), "after\n");
}

#[test]
fn save_preserves_set_id_bits_extended_attributes_and_reports_oversize_conflict() {
    let root = tempdir().unwrap();
    let path = root.path().join("notes.txt");
    fs::write(&path, "before\n").unwrap();
    // Group-executable plus set-group-ID: installing the mode before the
    // content would have the write clear `S_ISGID` again. The mode is read
    // back rather than assumed, because a kernel is allowed to refuse
    // `S_ISGID` to a process that is not in the file's group.
    fs::set_permissions(&path, Permissions::from_mode(0o2750)).unwrap();
    let installed = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
    // Darwin's xattr calls also take a resource-fork position and options.
    fn set_attribute(file: &File, name: &std::ffi::CStr, value: &[u8]) -> bool {
        let descriptor = std::os::fd::AsRawFd::as_raw_fd(file);
        // SAFETY: the descriptor is live and both the name and the value
        // outlive the call.
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::fsetxattr(
                descriptor,
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        // SAFETY: as above.
        #[cfg(target_os = "macos")]
        let result = unsafe {
            libc::fsetxattr(
                descriptor,
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        result == 0
    }
    fn get_attribute(file: &File, name: &std::ffi::CStr, value: &mut [u8]) -> isize {
        let descriptor = std::os::fd::AsRawFd::as_raw_fd(file);
        // SAFETY: the descriptor is live, and the buffer length is passed
        // exactly.
        #[cfg(target_os = "linux")]
        let read = unsafe {
            libc::fgetxattr(
                descriptor,
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        // SAFETY: as above.
        #[cfg(target_os = "macos")]
        let read = unsafe {
            libc::fgetxattr(
                descriptor,
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        read
    }
    let attribute = c"user.cagents.test";
    let file = File::open(&path).unwrap();
    let supported = set_attribute(&file, attribute, b"kept");
    drop(file);

    let outcome = save_file(
        root.path(),
        Path::new("notes.txt"),
        "after\n",
        blake3::hash(b"before\n"),
        false,
    )
    .unwrap();
    assert!(matches!(outcome, SaveOutcome::Saved { .. }));
    assert_eq!(fs::read_to_string(&path).unwrap(), "after\n");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
        installed,
        "a save must not drop the destination's set-ID bits"
    );
    if supported {
        let file = File::open(&path).unwrap();
        let mut value = [0_u8; 8];
        let read = get_attribute(&file, attribute, &mut value);
        assert_eq!(read, 4, "a save must carry the user's attributes across");
        assert_eq!(&value[..4], b"kept");
    }

    // A destination replaced by a file past the editable limit can never be
    // the baseline a buffer was loaded from, so it conflicts rather than
    // being read whole.
    let huge = File::options().write(true).open(&path).unwrap();
    huge.set_len(MAX_EDITABLE_FILE_BYTES + 1).unwrap();
    drop(huge);
    assert!(matches!(
        save_file(
            root.path(),
            Path::new("notes.txt"),
            "mine\n",
            blake3::hash(b"after\n"),
            false,
        )
        .unwrap(),
        SaveOutcome::Conflict { .. }
    ));
}

#[test]
fn file_operations_preserve_binary_contents_and_permissions_across_directories() {
    let root = tempdir().unwrap();
    fs::create_dir(root.path().join("copies")).unwrap();
    fs::create_dir(root.path().join("renamed")).unwrap();
    let contents = [0, 255, 1, 128].repeat(65_536);
    fs::write(root.path().join("source.bin"), &contents).unwrap();
    fs::set_permissions(
        root.path().join("source.bin"),
        Permissions::from_mode(0o751),
    )
    .unwrap();

    copy_file(
        root.path(),
        Path::new("source.bin"),
        Path::new("copies/file.bin"),
    )
    .unwrap();
    assert_eq!(fs::read(root.path().join("source.bin")).unwrap(), contents);
    assert_eq!(
        fs::read(root.path().join("copies/file.bin")).unwrap(),
        contents
    );
    rename_file(
        root.path(),
        Path::new("source.bin"),
        Path::new("renamed/file.bin"),
    )
    .unwrap();
    assert!(!root.path().join("source.bin").exists());
    for path in ["copies/file.bin", "renamed/file.bin"] {
        assert_eq!(fs::read(root.path().join(path)).unwrap(), contents);
        assert_eq!(
            fs::metadata(root.path().join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o751
        );
    }
    fs::write(root.path().join("copies/file.bin"), b"independent").unwrap();
    assert_eq!(
        fs::read(root.path().join("renamed/file.bin")).unwrap(),
        contents
    );
}

type FileOperation = fn(&Path, &Path, &Path) -> Result<(), FileIoError>;
const FILE_OPERATIONS: [FileOperation; 2] = [rename_file, copy_file];

#[test]
fn file_operations_never_replace_existing_entries() {
    for operation in FILE_OPERATIONS {
        let root = tempdir().unwrap();
        fs::write(root.path().join("source"), b"source").unwrap();
        fs::write(root.path().join("existing"), b"original destination").unwrap();
        symlink("absent", root.path().join("dangling")).unwrap();
        symlink("existing", root.path().join("link")).unwrap();
        fs::create_dir(root.path().join("directory")).unwrap();
        for destination in ["existing", "dangling", "link", "directory", "source"] {
            assert!(operation(root.path(), Path::new("source"), Path::new(destination)).is_err());
            assert_eq!(fs::read(root.path().join("source")).unwrap(), b"source");
            assert_eq!(
                fs::read(root.path().join("existing")).unwrap(),
                b"original destination"
            );
        }
        assert_eq!(
            fs::read_link(root.path().join("dangling")).unwrap(),
            Path::new("absent")
        );
        assert_eq!(
            fs::read_link(root.path().join("link")).unwrap(),
            Path::new("existing")
        );
        assert!(root.path().join("directory").is_dir());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 5);
    }
}

#[test]
fn file_operations_reject_traversal_and_symlink_boundaries() {
    for operation in FILE_OPERATIONS {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(root.path().join("source"), b"inside").unwrap();
        fs::write(outside.path().join("source"), b"outside").unwrap();
        fs::create_dir(root.path().join("real")).unwrap();
        symlink(outside.path(), root.path().join("escape")).unwrap();
        symlink("real", root.path().join("internal")).unwrap();
        symlink("source", root.path().join("source-link")).unwrap();
        for path in ["../source", "/source"] {
            assert_eq!(
                operation(root.path(), Path::new(path), Path::new("destination")),
                Err(FileIoError::InvalidRepositoryPath)
            );
            assert_eq!(
                operation(root.path(), Path::new("source"), Path::new(path)),
                Err(FileIoError::InvalidRepositoryPath)
            );
        }
        for source in ["source-link", "escape/source"] {
            assert_eq!(
                operation(root.path(), Path::new(source), Path::new("destination")),
                Err(FileIoError::OutsideWorktree)
            );
        }
        for destination in ["escape/destination", "internal/destination"] {
            assert_eq!(
                operation(root.path(), Path::new("source"), Path::new(destination)),
                Err(FileIoError::OutsideWorktree)
            );
        }
        assert_eq!(fs::read(root.path().join("source")).unwrap(), b"inside");
        assert_eq!(fs::read(outside.path().join("source")).unwrap(), b"outside");
        assert!(!outside.path().join("destination").exists());
        assert!(!root.path().join("destination").exists());
        assert!(!root.path().join("real/destination").exists());
    }
}

#[test]
fn file_operations_fail_without_creating_parents_or_moving_non_files() {
    for operation in FILE_OPERATIONS {
        let root = tempdir().unwrap();
        fs::write(root.path().join("source"), b"untouched").unwrap();
        fs::create_dir(root.path().join("directory")).unwrap();
        for (source, destination) in [
            ("missing", "destination"),
            ("directory", "destination"),
            ("source", "missing/destination"),
        ] {
            assert!(operation(root.path(), Path::new(source), Path::new(destination)).is_err());
        }
        assert_eq!(fs::read(root.path().join("source")).unwrap(), b"untouched");
        assert!(root.path().join("directory").is_dir());
        assert!(!root.path().join("missing").exists());
        assert!(!root.path().join("destination").exists());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }
}

#[test]
fn copy_collision_at_publication_preserves_both_files_and_removes_temporary() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("source"), b"source").unwrap();
    let result = copy_file_before_publish(
        root.path(),
        Path::new("source"),
        Path::new("destination"),
        || fs::write(root.path().join("destination"), b"concurrent creation"),
    );
    assert!(result.is_err());
    assert_eq!(fs::read(root.path().join("source")).unwrap(), b"source");
    assert_eq!(
        fs::read(root.path().join("destination")).unwrap(),
        b"concurrent creation"
    );
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
}

#[test]
fn copy_failure_after_streaming_removes_partial_output() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("source"), b"source").unwrap();
    let result = copy_file_before_publish(
        root.path(),
        Path::new("source"),
        Path::new("destination"),
        || Err(io::Error::other("injected publication failure")),
    );
    assert!(matches!(result, Err(FileIoError::Io(error)) if error.contains("injected")));
    assert_eq!(fs::read(root.path().join("source")).unwrap(), b"source");
    assert!(!root.path().join("destination").exists());
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn rename_publication_is_no_replace_between_pinned_parents() {
    let root = tempdir().unwrap();
    let outside = tempdir().unwrap();
    fs::create_dir(root.path().join("destination")).unwrap();
    fs::write(root.path().join("source"), b"source").unwrap();
    fs::write(root.path().join("destination/file"), b"existing").unwrap();
    let source_parent = Root::open(root.path()).unwrap();
    let destination_parent = Root::open(&root.path().join("destination")).unwrap();
    fs::rename(root.path().join("destination"), root.path().join("pinned")).unwrap();
    symlink(outside.path(), root.path().join("destination")).unwrap();

    assert!(
        fs_safety::rename_new_between(
            &source_parent,
            std::ffi::OsStr::new("source"),
            &destination_parent,
            std::ffi::OsStr::new("file"),
        )
        .is_err()
    );
    assert_eq!(fs::read(root.path().join("source")).unwrap(), b"source");
    assert_eq!(
        fs::read(root.path().join("pinned/file")).unwrap(),
        b"existing"
    );
    assert!(!outside.path().join("file").exists());
}

#[test]
fn copy_publication_cannot_follow_a_replaced_parent_symlink() {
    let root = tempdir().unwrap();
    let outside = tempdir().unwrap();
    fs::write(root.path().join("source"), b"source").unwrap();
    fs::create_dir(root.path().join("destination")).unwrap();
    copy_file_before_publish(
        root.path(),
        Path::new("source"),
        Path::new("destination/file"),
        || {
            fs::rename(root.path().join("destination"), root.path().join("pinned"))?;
            symlink(outside.path(), root.path().join("destination"))
        },
    )
    .unwrap();
    assert_eq!(fs::read(root.path().join("source")).unwrap(), b"source");
    assert_eq!(
        fs::read(root.path().join("pinned/file")).unwrap(),
        b"source"
    );
    assert!(!outside.path().join("file").exists());
    assert_eq!(fs::read_dir(root.path().join("pinned")).unwrap().count(), 1);
}

#[test]
fn rejects_traversal() {
    let root = tempdir().unwrap();
    assert_eq!(
        load_file(root.path(), Path::new("../outside"), PdfTone::Original),
        Err(FileIoError::InvalidRepositoryPath)
    );
}

#[test]
fn svg_preview_reuses_cached_fontdb_until_font_version_changes() {
    let first = svg_fontdb();
    let second = svg_fontdb();
    assert!(std::sync::Arc::ptr_eq(&first, &second));

    // Verify decode_svg works cleanly on repeated renders using the cache.
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="red"/></svg>"#;
    let rendered_a = decode_svg(svg).expect("first svg render");
    let rendered_b = decode_svg(svg).expect("second svg render");
    assert_eq!(rendered_a, rendered_b);

    // Verify the cache invalidates when the font version advances and
    // never regresses to an older version.
    let cache = std::sync::Mutex::new(None);
    let mut loads = 0usize;
    let a = cached_svg_fontdb(&cache, 1u32, || {
        loads += 1;
        resvg::usvg::fontdb::Database::new()
    });
    let b = cached_svg_fontdb(&cache, 1u32, || {
        loads += 1;
        resvg::usvg::fontdb::Database::new()
    });
    assert!(std::sync::Arc::ptr_eq(&a, &b));
    assert_eq!(loads, 1);

    let c = cached_svg_fontdb(&cache, 2u32, || {
        loads += 1;
        resvg::usvg::fontdb::Database::new()
    });
    assert!(!std::sync::Arc::ptr_eq(&a, &c));
    assert_eq!(loads, 2);

    let d = cached_svg_fontdb(&cache, 1u32, || {
        loads += 1;
        resvg::usvg::fontdb::Database::new()
    });
    assert!(std::sync::Arc::ptr_eq(&c, &d));
    assert_eq!(loads, 2);
}

#[test]
fn only_the_listed_file_or_folder_is_trashed() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("notes.md"), "notes").unwrap();
    std::fs::create_dir(root.path().join("drafts")).unwrap();
    std::os::unix::fs::symlink("notes.md", root.path().join("link")).unwrap();

    assert!(TrashEntry::find(root.path(), Path::new("link")).is_err());
    assert!(TrashEntry::find(root.path(), Path::new("../escape")).is_err());
    assert!(TrashEntry::find(root.path(), Path::new("drafts")).is_ok());

    let entry = TrashEntry::find(root.path(), Path::new("notes.md")).unwrap();
    let found = || std::fs::symlink_metadata(root.path().join("notes.md")).unwrap();
    entry.check(&found()).unwrap();
    // Kept under another name, so its inode number can't be given out again.
    std::fs::rename(root.path().join("notes.md"), root.path().join("moved.md")).unwrap();
    std::fs::write(root.path().join("notes.md"), "another file").unwrap();
    assert!(entry.check(&found()).is_err());
}

/// A disk image's volume, attached while this lives.
#[cfg(target_os = "macos")]
struct Volume {
    mount: std::path::PathBuf,
}

#[cfg(target_os = "macos")]
impl Volume {
    /// Makes a volume holding `notes.md` in `scratch`, then attaches it with
    /// `options`.
    fn attach(scratch: &Path, filesystem: &str, options: &[&str]) -> Self {
        let name = filesystem.replace([' ', '+'], "");
        let source = scratch.join(format!("{name}-source"));
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("notes.md"), "notes").unwrap();
        let image = scratch.join(format!("{name}.dmg"));
        let mount = scratch.join(&name);
        std::fs::create_dir(&mount).unwrap();
        let hdiutil = |arguments: &[&std::ffi::OsStr]| {
            let status = std::process::Command::new("/usr/bin/hdiutil")
                .args(arguments)
                .status()
                .unwrap();
            assert!(status.success(), "hdiutil {arguments:?}");
        };
        hdiutil(&[
            "create".as_ref(),
            "-volname".as_ref(),
            "CAGENTS".as_ref(),
            "-size".as_ref(),
            "40m".as_ref(),
            "-fs".as_ref(),
            filesystem.as_ref(),
            "-format".as_ref(),
            "UDRW".as_ref(),
            "-srcfolder".as_ref(),
            source.as_os_str(),
            image.as_os_str(),
        ]);
        let mut attach: Vec<&std::ffi::OsStr> = vec![
            "attach".as_ref(),
            "-nobrowse".as_ref(),
            "-mountpoint".as_ref(),
            mount.as_os_str(),
        ];
        attach.extend(options.iter().map(std::ffi::OsStr::new));
        attach.push(image.as_os_str());
        hdiutil(&attach);
        Self { mount }
    }
}

#[cfg(target_os = "macos")]
impl Drop for Volume {
    fn drop(&mut self) {
        let _ = std::process::Command::new("/usr/bin/hdiutil")
            .args(["detach", "-quiet", "-force"])
            .arg(&self.mount)
            .status();
    }
}

/// Asks the Trash to take `file` in `folder`. Whatever it answers, the file's
/// text must still be somewhere: in this person's or the volume's Trash, or
/// untouched.
#[cfg(target_os = "macos")]
async fn trash_keeps_the_file(folder: &Path, file: &str) -> Result<(), FileIoError> {
    let source = folder.join(file);
    let before = std::fs::read(&source).unwrap();
    let answer = trash_entry(folder, Path::new(file)).await;
    eprintln!("trash {}: {answer:?}", source.display());
    if answer.is_ok() {
        assert!(!source.exists());
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        // SAFETY: getuid has no preconditions.
        let user = unsafe { libc::getuid() };
        let places = [
            home.join(".Trash"),
            folder.join(format!(".Trashes/{user}")),
            folder.join(format!(".Trash-{user}")),
        ];
        let kept = places
            .iter()
            .find(|place| std::fs::read(place.join(file)).is_ok_and(|text| text == before));
        assert!(kept.is_some(), "{} is in no Trash", source.display());
    } else {
        assert_eq!(std::fs::read(&source).unwrap(), before);
    }
    answer
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "puts files in this Mac's Trash; scripts/test-macos runs it"]
async fn the_trash_takes_a_file_or_leaves_it_alone() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = tempdir().unwrap();
    let scratch = scratch.path().canonicalize().unwrap();

    let name = format!("cagents-trash-test-{}.md", std::process::id());
    std::fs::write(scratch.join(&name), "notes").unwrap();
    trash_keeps_the_file(&scratch, &name).await.unwrap();
    let locked = scratch.join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("notes.md"), "notes").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let refused = trash_keeps_the_file(&locked, "notes.md").await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(refused.is_err());

    let read_only = Volume::attach(&scratch, "HFS+", &["-readonly"]);
    assert!(
        trash_keeps_the_file(&read_only.mount, "notes.md")
            .await
            .is_err()
    );
    // Each may take the file or refuse it, so only its text is asserted. The
    // names differ, since they may end up in one Trash.
    let mut others = vec![];
    for filesystem in ["APFS", "MS-DOS FAT32"] {
        others.push(Volume::attach(&scratch, filesystem, &[]));
    }
    let mut folders: Vec<_> = others.iter().map(|volume| volume.mount.clone()).collect();
    // A network share, which scripts/test-macos mounts on a runner.
    folders.extend(std::env::var_os("CAGENTS_TEST_NETWORK_SHARE").map(Into::into));
    for (index, folder) in folders.iter().enumerate() {
        let name = format!("cagents-trash-test-{}-{index}.md", std::process::id());
        std::fs::write(folder.join(&name), format!("notes {index}")).unwrap();
        let _ = trash_keeps_the_file(folder, &name).await;
    }
}

#[test]
fn deleting_a_folder_removes_links_in_it_without_following_them() {
    let root = tempdir().unwrap();
    let outside = tempdir().unwrap();
    std::fs::write(outside.path().join("kept.txt"), "kept").unwrap();
    std::fs::create_dir_all(root.path().join("doomed/nested/deeper")).unwrap();
    std::fs::write(root.path().join("doomed/nested/deeper/file.txt"), "x").unwrap();
    symlink(outside.path(), root.path().join("doomed/nested/link")).unwrap();
    std::fs::write(root.path().join("beside.txt"), "beside").unwrap();

    delete_entry(root.path(), Path::new("doomed")).unwrap();

    assert!(!root.path().join("doomed").exists());
    assert!(root.path().join("beside.txt").exists());
    assert_eq!(
        std::fs::read_to_string(outside.path().join("kept.txt")).unwrap(),
        "kept",
        "a link is removed as itself, never through"
    );
    assert!(delete_entry(root.path(), Path::new("")).is_err());
    assert!(delete_entry(root.path(), Path::new("../escape")).is_err());
}

#[test]
fn a_folder_renames_beside_itself_but_never_into_itself_or_over_anything() {
    let root = tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("old/inner")).unwrap();
    std::fs::write(root.path().join("old/inner/file.txt"), "x").unwrap();
    std::fs::create_dir(root.path().join("taken")).unwrap();
    std::fs::write(root.path().join("plain.txt"), "plain").unwrap();
    symlink(root.path().join("old"), root.path().join("link")).unwrap();

    assert!(rename_directory(root.path(), Path::new("old"), Path::new("old/inner/x")).is_err());
    assert!(rename_directory(root.path(), Path::new("old"), Path::new("taken")).is_err());
    assert!(rename_directory(root.path(), Path::new("plain.txt"), Path::new("p")).is_err());
    assert!(
        rename_directory(root.path(), Path::new("link"), Path::new("moved")).is_err(),
        "a link to a folder is not the folder"
    );
    rename_directory(root.path(), Path::new("old"), Path::new("new")).unwrap();
    assert_eq!(
        std::fs::read_to_string(root.path().join("new/inner/file.txt")).unwrap(),
        "x"
    );
    assert!(!root.path().join("old").exists());
}

#[test]
fn new_entries_make_missing_folders_and_never_replace_or_follow_links() {
    let root = tempdir().unwrap();
    let outside = tempdir().unwrap();
    std::fs::write(root.path().join("taken.txt"), "taken").unwrap();
    symlink(outside.path(), root.path().join("out")).unwrap();

    create_file(root.path(), Path::new("a/b/new.txt")).unwrap();
    assert_eq!(
        std::fs::read_to_string(root.path().join("a/b/new.txt")).unwrap(),
        ""
    );
    create_directory(root.path(), Path::new("c/d")).unwrap();
    assert!(root.path().join("c/d").is_dir());

    assert!(create_file(root.path(), Path::new("taken.txt")).is_err());
    assert_eq!(
        std::fs::read_to_string(root.path().join("taken.txt")).unwrap(),
        "taken"
    );
    assert!(create_directory(root.path(), Path::new("c/d")).is_err());
    assert!(create_file(root.path(), Path::new("out/escaped.txt")).is_err());
    assert!(create_directory(root.path(), Path::new("out/escaped")).is_err());
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}
