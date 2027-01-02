//! The images in a bot's instructions: files here, kept in this computer's image
//! store before a definition names them.
use super::*;
use cagents::{
    automations::images::MAX_IMAGES,
    chat::{ImageReference, attachment_assets as assets},
};

/// Said of any command that would have to read or write another device's store.
pub(super) const LOCAL_ONLY: &str = "The images of a bot on another device can't be read or added from here. Run the command on that device.";

/// Keeps the image in each of `files`.
pub(super) fn keep(files: &[PathBuf]) -> Result<Vec<ImageReference>, AppError> {
    let failed = |error: String| AppError::new("automation_image", error);
    if files.is_empty() {
        return Ok(Vec::new());
    }
    if cagents::device::is_remote() {
        return Err(failed(LOCAL_ONLY.into()));
    }
    if files.len() > MAX_IMAGES {
        return Err(failed(format!(
            "Instructions can have at most {MAX_IMAGES} images"
        )));
    }
    // All of them are read before any is kept.
    let read = files
        .iter()
        .map(|path| {
            let bytes = read(path).map_err(|error| in_definition(path, failed(error)))?;
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            Ok((path, name, bytes))
        })
        .collect::<Result<Vec<_>, AppError>>()?;
    read.into_iter()
        .map(|(path, name, bytes)| {
            reference(&bytes, &name).map_err(|error| in_definition(path, failed(error)))
        })
        .collect()
}

/// Keeps the image in `bytes`, called `name`.
pub(super) fn reference(bytes: &[u8], name: &str) -> Result<ImageReference, String> {
    assets::stage_once(bytes, name)?
        .reference
        .ok_or_else(|| "The image wasn't kept".into())
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    if !file.metadata().is_ok_and(|found| found.is_file()) {
        return Err("This isn't a file".into());
    }
    let mut bytes = Vec::new();
    file.take(assets::MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > assets::MAX_IMAGE_BYTES {
        return Err(format!(
            "The image is larger than {} MiB",
            assets::MAX_IMAGE_BYTES / 1024 / 1024
        ));
    }
    if assets::image_extension(&bytes).is_none() {
        return Err("This isn't a PNG, JPEG, GIF or WebP image".into());
    }
    Ok(bytes)
}

/// The name of `image`, and where whoever reads this can open it.
pub(super) fn shown(image: &ImageReference) -> String {
    let name = hidden_text::shown_line(&image.name);
    if cagents::device::is_remote() {
        return format!("{name} (on that device)");
    }
    match assets::attachment(image) {
        Ok(kept) => format!(
            "{name} ({})",
            super::super::format::plain(&kept.path.to_string_lossy())
        ),
        Err(_) => format!("{name} (no longer kept on this computer)"),
    }
}

/// Refuses `images` unless whoever reads this can open each: approving a
/// request agrees to what its images show too.
pub(super) fn at_hand(images: &[ImageReference]) -> Result<(), AppError> {
    let refused = |why: String| Err(AppError::new("automation_image", why));
    if images.is_empty() {
        return Ok(());
    }
    if cagents::device::is_remote() {
        return refused("The images in these instructions are on another device, so you can't look at them from here. Approve the request in the window, or run the command on that device.".into());
    }
    match images
        .iter()
        .find(|image| assets::attachment(image).is_err())
    {
        Some(gone) => refused(format!(
            "{} in these instructions, “{}”, is no longer kept on this computer, so you can't look at it. Decline the request and ask for a new one.",
            gone.label(),
            hidden_text::shown_line(&gone.name)
        )),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_image_files_are_kept_and_the_same_one_once() {
        assets::with_test_image(|_| {
            let folder = tempfile::tempdir().unwrap();
            let file = |name: &str, bytes: &[u8]| {
                let path = folder.path().join(name);
                std::fs::write(&path, bytes).unwrap();
                path
            };
            let page = file("page.png", &assets::fixture_bytes("page"));
            let first = keep(std::slice::from_ref(&page)).unwrap();
            assert_eq!(first[0].name, "page.png");
            // A request made again is the same request.
            assert_eq!(keep(std::slice::from_ref(&page)).unwrap(), first);

            // What it is goes by what it holds.
            let notes = file("notes.png", b"Not an image");
            let missing = folder.path().join("missing.png");
            for (path, why) in [
                (&notes, "isn't a PNG, JPEG, GIF or WebP image"),
                (&missing, "No such file"),
                (&folder.path().to_path_buf(), "isn't a file"),
            ] {
                let refusal = keep(&[page.clone(), path.clone()]).unwrap_err();
                assert!(refusal.message.contains(why), "{}", refusal.message);
            }
            let many = vec![page; MAX_IMAGES + 1];
            assert!(
                keep(&many)
                    .unwrap_err()
                    .message
                    .contains("at most 32 images")
            );
        });
    }
}
