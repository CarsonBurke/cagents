//! Image handles are shared with the transcript's cache. Opening the gallery
//! does not decode base64, read a file, or copy a pixel buffer.
use super::*;
mod canvas;
pub(super) mod clipboard;
pub(super) mod figure;
mod holder;
pub(super) use cagents_ui_transcript::chat_ui::image_preview as preview;
mod stored_copy;
pub(in crate::app) use stored_copy::Failure as StoredCopyFailure;
pub(super) mod tiles;
#[cfg(test)]
pub(in crate::app) use cagents_ui_transcript::chat_ui::image_decode::bytes_handle;
pub(in crate::app) use cagents_ui_transcript::chat_ui::image_decode::{
    Budget, DECODE_BUDGET, DecodeAdmission, Loaded, Pressure, bounded_handle, budget,
    decode_handle, read_file, thumbnail,
};
pub(in crate::app) use clipboard::{ImageCommand, ImageRef};

// Tiles are decoded small, so a turn's gallery stays loaded as a whole.
pub(super) const RECENT_IMAGES: usize = 16;

/// How large a transcript image is decoded: as large as the place it is drawn
/// needs on a display of up to twice the logical resolution, so a preview
/// never holds, uploads or scales down the pixels of the whole picture. The
/// viewer and Copy image read the whole picture again when they need it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Fit {
    /// A tile of a gallery: [`tiles::TILE_WIDTH`] by [`tiles::TILE_HEIGHT`].
    Tile,
    /// A picture alone: at most [`preview::MAX_HEIGHT`] tall and as wide as
    /// the reading column.
    Alone,
    /// Every pixel, for the viewer and the clipboard.
    Full,
}
impl Fit {
    fn bound(self) -> Option<(u32, u32)> {
        let doubled = |width: f32, height: f32| Some(((width * 2.0) as u32, (height * 2.0) as u32));
        match self {
            Self::Tile => doubled(tiles::TILE_WIDTH, tiles::TILE_HEIGHT),
            Self::Alone => doubled(super::layout::READING_COLUMN, preview::MAX_HEIGHT),
            Self::Full => None,
        }
    }
    /// Whether pixels of `size` were read whole at this fit: a picture
    /// smaller than the fit on both sides was not reduced, and one that meets
    /// it on either side may have been.
    fn holds(self, (width, height): (u32, u32)) -> bool {
        self.bound()
            .is_none_or(|(most_wide, most_tall)| width < most_wide && height < most_tall)
    }
}

/// Where Open in another app sends an image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum External {
    /// A web address, or a file on this computer, for the system's opener.
    Url(Url),
    /// A file on the device a device window works on, copied here first.
    Device(PathBuf),
    /// An image the app stores itself, read through its receipt on the
    /// device this window works on when `remote`, and copied to this
    /// computer's cache first. Its snapshot path is never handed on.
    Stored {
        reference: chat::ImageReference,
        remote: bool,
    },
}

impl Cagents {
    /// Opens `external`, shown in the pane `asker`, in another app.
    pub(in crate::app) fn open_image_externally(
        &mut self,
        external: External,
        asker: Option<CardId>,
    ) -> Task<Message> {
        match external {
            External::Url(url) => {
                let path = (url.scheme() == "file")
                    .then(|| url.to_file_path().ok())
                    .flatten();
                if let Some(path) = &path
                    && self.refuse_in_deleting_worktree(path)
                {
                    return Task::none();
                }
                cosmic::task::future(async move {
                    match path {
                        Some(path) => Message::SystemFileOpened {
                            name: super::super::file_ui::file_name(&path),
                            in_dialog: false,
                            result: open_external(url).await,
                        },
                        None => Message::ExternalLinkOpened(open_external(url).await.map(drop)),
                    }
                })
            }
            External::Device(path) => self.open_device_file_in_system(path, asker),
            External::Stored { reference, remote } => {
                self.open_stored_image_in_system(reference, remote)
            }
        }
    }

    /// Opens an image the app stores itself in another app: reads it
    /// through its receipt off the UI thread, on the device when `remote`,
    /// keeps a private copy here and hands that to the system's opener.
    /// Pressing again while it is on its way starts nothing new.
    fn open_stored_image_in_system(
        &mut self,
        reference: chat::ImageReference,
        remote: bool,
    ) -> Task<Message> {
        if self.workspace_inputs_blocked() {
            return Task::none();
        }
        let digest = reference.sha256.clone();
        if let Some(notice) = self.external_opens.stored_image_opens.get(&digest) {
            // Already on its way: say again how it is going, in case its
            // notice was dismissed.
            if let Some(notice) = notice {
                self.status = Some(notice.clone());
            }
            return Task::none();
        }
        let label = reference.label();
        // Reading from the device can take a moment; this computer's own
        // store answers before a notice could be read.
        let notice = remote.then(|| {
            let device = crate::device::selected()
                .map_or_else(|| "the device".to_owned(), |device| device.name.clone());
            TransientNotice::progress(
                Raised::Asked,
                NoticeKey::StoredImageOpen(digest.clone()),
                format!("Opening {label} from {device}…"),
            )
        });
        if let Some(notice) = &notice {
            self.status = Some(notice.clone());
        }
        self.external_opens
            .stored_image_opens
            .insert(digest, notice);
        cosmic::task::future(async move {
            let kept = reference.clone();
            let result = tokio::task::spawn_blocking(move || stored_copy::keep(&kept, remote))
                .await
                .unwrap_or_else(|error| Err(StoredCopyFailure::Stopped(error.to_string())));
            Message::StoredImageKept {
                label,
                reference,
                result,
            }
        })
    }

    /// A stored image's copy for another app is ready, or why it isn't.
    pub(in crate::app) fn stored_image_kept(
        &mut self,
        label: String,
        reference: chat::ImageReference,
        result: Result<PathBuf, StoredCopyFailure>,
    ) -> Task<Message> {
        let digest = &reference.sha256;
        if self
            .external_opens
            .stored_image_opens
            .remove(digest)
            .flatten()
            .is_some()
        {
            self.resolve_notice(NoticeKey::StoredImageOpen(digest.clone()));
        }
        match result {
            Ok(copy) => {
                // Its copy was read, so every viewer may offer it again.
                self.stored_image_readable(&reference, None);
                self.hand_to_system_as(&copy, label, false)
            }
            Err(failure) => {
                let recovery = failure
                    .recovery()
                    .map_or_else(String::new, |recovery| format!(" {recovery}."));
                let notice = TransientNotice::error(
                    Raised::Asked,
                    format!(
                        "Couldn't open {label} in another app. {}.{recovery}",
                        failure.reason()
                    ),
                );
                self.status = Some(match failure.detail() {
                    Some(detail) => notice.with_details(detail),
                    None => notice,
                });
                // A viewer showing the image no longer offers it.
                if let StoredCopyFailure::Unreadable(unreadable) = &failure {
                    self.stored_image_readable(&reference, Some(unreadable));
                }
                Task::none()
            }
        }
    }
}

pub(super) async fn open_external(url: Url) -> Result<crate::file_manager::Opened, String> {
    open_external_with(url, crate::file_manager::open_system_url).await
}

async fn open_external_with<F, Fut>(
    url: Url,
    opener: F,
) -> Result<crate::file_manager::Opened, String>
where
    F: FnOnce(Url) -> Fut,
    Fut: std::future::Future<Output = Result<crate::file_manager::Opened, String>>,
{
    if url.scheme() == "file" {
        let path = url
            .to_file_path()
            .map_err(|_| "The image link does not name a local file".to_owned())?;
        tokio::task::spawn_blocking(move || {
            let checked = || -> std::io::Result<()> {
                let file = crate::file_read::Reader::open_nonblocking(&path)?;
                if !file.info.regular {
                    return Err(std::io::Error::other("the image is not a regular file"));
                }
                if file.info.bytes > chat::MAX_INLINE_IMAGE_BYTES as u64 {
                    return Err(std::io::Error::other("the image exceeds the preview file limit"));
                }
                Ok(())
            };
            checked().map_err(|error| format!("Cannot open image {} on this device: {error}. Paths are literal; choose a concrete existing image.", path.display()))
        }).await.map_err(|error| format!("Could not check the image file: {error}"))??;
    }
    opener(url).await
}
#[derive(Clone, PartialEq, Eq, Hash)]
pub(in crate::app) struct Origin {
    root: PathBuf,
    child: bool,
    device: Option<String>,
}
impl Origin {
    fn of(runtime: &Runtime) -> Self {
        Self {
            root: runtime.session.launch.recipe.working_directory.clone(),
            child: runtime.selected_subagent.is_some(),
            device: crate::device::selected().map(|device| device.name.clone()),
        }
    }
}
/// A transcript preview: its pixels, why they couldn't be drawn, or why
/// the app's stored copy of them couldn't be read at all.
fn load(item: &chat::Item, origin: &Origin, fit: Fit, admission: DecodeAdmission) -> Viewed {
    load_fit_with_request(
        item,
        origin,
        fit,
        admission,
        crate::device_service::request,
        crate::device_service::stored_image::read,
    )
}
#[cfg(test)]
fn load_with_request(
    item: &chat::Item,
    origin: &Origin,
    request: impl FnOnce(
        crate::device_service::Operation,
    ) -> Result<crate::device_service::Reply, String>,
) -> Loaded {
    // These fixtures assert the result after decoding, as the viewer does.
    // Other tests in this process can temporarily hold the shared decoder.
    match load_fit_with_request(
        item,
        origin,
        Fit::Full,
        DecodeAdmission::Wait,
        request,
        |_| panic!("a file image must not be read as a stored one"),
    ) {
        Viewed::Loaded(loaded) => loaded,
        Viewed::Unreadable(_) => unreachable!("a file image has no stored copy"),
    }
}
/// [`load_with_request`] for a stored image, read from the device through
/// `read_device`.
#[cfg(test)]
fn load_stored_with(
    item: &chat::Item,
    origin: &Origin,
    read_device: impl FnOnce(&chat::ImageReference) -> Result<Vec<u8>, DeviceFailure>,
) -> Viewed {
    load_fit_with_request(
        item,
        origin,
        Fit::Full,
        DecodeAdmission::Wait,
        |_| panic!("a stored image must not be read by path"),
        read_device,
    )
}
fn load_fit_with_request(
    item: &chat::Item,
    origin: &Origin,
    fit: Fit,
    admission: DecodeAdmission,
    request: impl FnOnce(
        crate::device_service::Operation,
    ) -> Result<crate::device_service::Reply, String>,
    read_device: impl FnOnce(&chat::ImageReference) -> Result<Vec<u8>, DeviceFailure>,
) -> Viewed {
    let ItemContent::Image {
        path, reference, ..
    } = &item.content
    else {
        return Loaded::Unavailable.into();
    };
    if let Some(reference) = reference {
        return managed_read(
            reference,
            origin.device.is_some(),
            fit.bound(),
            admission,
            read_device,
        )
        .map_or_else(Viewed::Unreadable, Viewed::Loaded);
    }
    if path.starts_with("data:image/") {
        let bytes = (path.len() <= chat::MAX_INLINE_IMAGE_URL_BYTES)
            .then(|| path.split_once(";base64,"))
            .flatten()
            .and_then(|(_, encoded)| {
                base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .ok()
            });
        return bytes.map_or(Loaded::Unavailable.into(), |bytes| {
            decode_handle(
                &bytes,
                budget(),
                fit.bound(),
                chat::MAX_INLINE_IMAGE_BYTES,
                admission,
            )
            .into()
        });
    }
    load_file_with_request(Path::new(path), origin, fit, admission, request).into()
}
fn load_file_with_request(
    path: &Path,
    origin: &Origin,
    fit: Fit,
    admission: DecodeAdmission,
    request: impl FnOnce(
        crate::device_service::Operation,
    ) -> Result<crate::device_service::Reply, String>,
) -> Loaded {
    match file_bytes_with_request(path, origin, request) {
        Ok(bytes) => match decode_handle(
            &bytes,
            budget(),
            fit.bound(),
            chat::MAX_INLINE_IMAGE_BYTES,
            admission,
        ) {
            Loaded::Unavailable => Loaded::Failed(format!(
                "Cannot preview {path:?} on {}: unsupported, damaged or oversized image.",
                origin.device.as_deref().unwrap_or("this device")
            )),
            loaded => loaded,
        },
        Err(error) => Loaded::Failed(error),
    }
}

/// The encoded bytes of the image file `path` names, read on the device
/// `origin` names and within the inline image limit, before any decoding.
fn file_bytes_with_request(
    path: &Path,
    origin: &Origin,
    request: impl FnOnce(
        crate::device_service::Operation,
    ) -> Result<crate::device_service::Reply, String>,
) -> Result<Vec<u8>, String> {
    if path.as_os_str().is_empty() {
        return Err("The attachment does not provide an image file path.".into());
    }
    if path.as_os_str().as_encoded_bytes().len() > 4096 {
        return Err("The attachment's image path exceeds 4096 bytes.".into());
    }
    // Never interpret a child's relative name through its parent's cwd.
    if origin.child && !path.is_absolute() {
        return Err(format!(
            "Cannot preview {path:?}: the child chat's working directory is unavailable. Ask for a concrete absolute image path."
        ));
    }
    if !path.is_absolute()
        && path
            .to_str()
            .is_some_and(|path| Url::parse(path).is_ok_and(|url| !url.scheme().is_empty()))
    {
        return Err(
            "This attachment needs a concrete image file path or inline image data.".into(),
        );
    }
    let bytes = if origin.device.is_some() {
        // No fallback to the displaying computer, including for an old daemon
        // that does not understand ReadImage. Its namespace is unrelated.
        request(crate::device_service::Operation::ReadImage {
            root: origin.root.clone(),
            path: path.to_owned(),
        })
        .and_then(|reply| match reply {
            crate::device_service::Reply::Image(bytes)
                if bytes.len() <= crate::device_service::MAX_DEVICE_IMAGE_BYTES => Ok(bytes),
            _ => Err("the selected device did not return a supported image preview; if it runs another cagents version, update it from the device banner or with `cagents device update`".into()),
        })
    } else {
        crate::device_service::read_image_file(&origin.root, path, chat::MAX_INLINE_IMAGE_BYTES)
    };
    bytes.map_err(|error| {
        let hint = if path
            .to_string_lossy()
            .chars()
            .any(|ch| matches!(ch, '*' | '?' | '[' | '{' | '}'))
        {
            " Paths are literal; attach each concrete image instead of brace or wildcard shorthand."
        } else {
            ""
        };
        format!(
            "Cannot preview {path:?} on {}: {error}{hint}",
            origin.device.as_deref().unwrap_or("this device")
        )
    })
}

/// Explicit device-file links share transcript image admission, without
/// listing the containing directory or trying the displaying computer.
pub(in crate::app) async fn file_preview(
    path: PathBuf,
    device: Option<String>,
) -> Result<iced::widget::image::Handle, String> {
    let origin = Origin {
        root: PathBuf::from("/"),
        child: false,
        device,
    };
    let description = format!(
        "{} on {}",
        path.display(),
        origin.device.as_deref().unwrap_or("this device")
    );
    if !path.is_absolute() {
        return Err(format!(
            "Cannot preview {description}: an absolute device path is required."
        ));
    }
    match worker(move || {
        load_file_with_request(
            &path,
            &origin,
            Fit::Full,
            DecodeAdmission::Wait,
            crate::device_service::request,
        )
    })
    .await
    {
        Loaded::Ready(handle) => Ok(handle),
        Loaded::Failed(error) => Err(error),
        Loaded::Unavailable => Err(format!(
            "Cannot preview {description}: unsupported, damaged or oversized image."
        )),
        Loaded::Deferred(_) => Err(format!(
            "Cannot preview {description}: image preview capacity is full. Close other image previews and try again."
        )),
    }
}
/// Managed image identity is resolved by its owning backend. UI path hints
/// never authorize a read, including after history restoration across roots.
fn managed_with_request(
    reference: &chat::ImageReference,
    remote: bool,
    bound: Option<(u32, u32)>,
    admission: DecodeAdmission,
    read_device: impl FnOnce(&chat::ImageReference) -> Result<Vec<u8>, DeviceFailure>,
) -> Loaded {
    managed_read(reference, remote, bound, admission, read_device)
        .unwrap_or_else(|unreadable| Loaded::Failed(unreadable.preview()))
}
/// [`managed_with_request`], telling a stored copy that couldn't be read
/// from pixels that were read but couldn't be drawn.
fn managed_read(
    reference: &chat::ImageReference,
    remote: bool,
    bound: Option<(u32, u32)>,
    admission: DecodeAdmission,
    read_device: impl FnOnce(&chat::ImageReference) -> Result<Vec<u8>, DeviceFailure>,
) -> Result<Loaded, Unreadable> {
    let bytes = managed_bytes(reference, remote, read_device)?;
    Ok(
        match decode_handle(
            &bytes,
            budget(),
            bound,
            chat::MAX_INLINE_IMAGE_BYTES,
            admission,
        ) {
            Loaded::Unavailable => Loaded::Failed(format!(
                "Can't preview {}. It's unsupported, damaged, or larger than the 16 MiB preview limit.",
                reference.label()
            )),
            loaded => loaded,
        },
    )
}
/// The encoded bytes of the managed image `reference` names, from its
/// receipt in this computer's store or, when `remote`, through `read_device`
/// from the device's. A UI path hint never takes part.
fn managed_bytes(
    reference: &chat::ImageReference,
    remote: bool,
    read_device: impl FnOnce(&chat::ImageReference) -> Result<Vec<u8>, DeviceFailure>,
) -> Result<Vec<u8>, Unreadable> {
    let unreadable = |cause, detail| Unreadable {
        label: reference.label(),
        cause,
        detail,
    };
    if let Err(error) = reference.validate() {
        return Err(unreadable(
            Cause::Store(ReadErrorKind::Invalid, None),
            error,
        ));
    }
    if remote {
        let device = || crate::device::selected().map(|device| device.name.clone());
        match read_device(reference) {
            Ok(bytes) if bytes.len() <= MAX_STORED_IMAGE_BYTES => Ok(bytes),
            Ok(_) | Err(DeviceFailure::Unexpected) => Err(unreadable(
                Cause::Unexpected(device()),
                "The selected device did not return this image in a form this version reads."
                    .into(),
            )),
            Err(DeviceFailure::Store(error)) => Err(unreadable(
                Cause::Store(error.kind, Some(device())),
                error.to_string(),
            )),
            Err(DeviceFailure::Failed(error)) => Err(unreadable(Cause::Device(device()), error)),
        }
    } else {
        // This computer's store is read as large as it keeps them, so one
        // too large to preview can still open in another app.
        chat::attachment_assets::read(reference, MAX_STORED_IMAGE_BYTES)
            .map_err(|error| unreadable(Cause::Store(error.kind, None), error.to_string()))
    }
}

use crate::device_service::stored_image::Failure as DeviceFailure;
use chat::attachment_assets::ReadErrorKind;

/// The most a stored image may be: as large as the store keeps.
const MAX_STORED_IMAGE_BYTES: usize = chat::attachment_assets::MAX_IMAGE_BYTES as usize;

/// Why the app's stored copy of an image couldn't be read, from this
/// computer's store or the device a window works on, so another app
/// couldn't be given it either.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable {
    /// The image's name, as its caption gives it.
    label: String,
    cause: Cause,
    /// The store's or the device's own words, which name the image.
    detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Cause {
    /// A store, for the reason it gave: this computer's, or a device's.
    Store(ReadErrorKind, Option<Device>),
    /// The device didn't send it, and said why only in words, if at all.
    Device(Device),
    /// The device sent something other than an image this version can take.
    Unexpected(Device),
    /// The conversation is on another computer than the window's primary,
    /// named as the window calls it, whose images this window doesn't read
    /// yet.
    Elsewhere(String),
}

/// The device a window works on, by its name when it has one.
type Device = Option<String>;

/// `device` as a sentence's subject.
fn subject(device: &Device) -> &str {
    device.as_deref().unwrap_or("The device")
}

/// `device` within a sentence.
fn object(device: &Device) -> &str {
    device.as_deref().unwrap_or("the device")
}

impl Unreadable {
    /// Why, in a sentence that doesn't name the image and has no full stop,
    /// for a disabled control's tooltip or to follow a notice that names it.
    pub(in crate::app) fn reason(&self) -> String {
        match &self.cause {
            Cause::Store(ReadErrorKind::Invalid, _) => "The chat's record of it is damaged".into(),
            Cause::Store(ReadErrorKind::Foreign, None) => "It's stored on another computer".into(),
            Cause::Store(ReadErrorKind::Foreign, Some(device)) => {
                format!("It's stored on another computer, not {}", object(device))
            }
            Cause::Store(ReadErrorKind::Missing, _) => {
                "Its stored copy is missing or has changed".into()
            }
            Cause::Store(ReadErrorKind::TooLarge { limit }, _) => format!(
                "It's larger than the {} MiB an image may be",
                limit.div_ceil(1024 * 1024)
            ),
            Cause::Store(ReadErrorKind::Storage, None) => {
                "This computer's image storage couldn't be read".into()
            }
            Cause::Store(ReadErrorKind::Storage, Some(device)) => {
                format!("{}'s image storage couldn't be read", subject(device))
            }
            Cause::Device(device) => format!("{} didn't send it", subject(device)),
            Cause::Unexpected(device) => {
                format!("{} sent a reply this version can't use", subject(device))
            }
            Cause::Elsewhere(on) => format!("It's on {on}, so this window can't show it yet"),
        }
    }
    /// What the person can do about it, as a sentence with no full stop.
    pub(in crate::app) fn recovery(&self) -> Option<&'static str> {
        match self.cause {
            Cause::Store(ReadErrorKind::Invalid | ReadErrorKind::Missing, _) => {
                Some("Attach the image again")
            }
            Cause::Store(ReadErrorKind::Foreign, None) => {
                Some("Attach the image again on this computer")
            }
            // A device window attaches it on the device.
            Cause::Store(ReadErrorKind::Foreign, Some(_)) => Some("Attach the image again"),
            Cause::Unexpected(_) => {
                Some("Update cagents on the device from its banner or with `cagents device update`")
            }
            _ => None,
        }
    }
    /// Whether reading it again may find it: its store or the device failed
    /// to answer, rather than refusing the image.
    pub(super) fn passing(&self) -> bool {
        matches!(
            self.cause,
            Cause::Store(ReadErrorKind::Storage, _) | Cause::Device(_)
        )
    }
    /// What the store or device said, for a notice's details, when it says
    /// more than [`Self::reason`] and [`Self::recovery`]: the store's own
    /// words for its other refusals only restate them.
    pub(in crate::app) fn detail(&self) -> Option<&str> {
        match self.cause {
            Cause::Store(ReadErrorKind::Storage, _) | Cause::Device(_) => Some(&self.detail),
            Cause::Store(..) | Cause::Unexpected(_) | Cause::Elsewhere(_) => None,
        }
    }
    /// Why `item`, in a conversation on another computer than the window's
    /// primary, isn't shown: nothing of it is read here.
    fn elsewhere(item: &chat::Item, on: &str) -> Self {
        let label = match &item.content {
            ItemContent::Image {
                reference: Some(reference),
                ..
            } => reference.label(),
            _ => "this image".into(),
        };
        Self {
            label,
            cause: Cause::Elsewhere(on.to_owned()),
            detail: String::new(),
        }
    }
    /// The store's answer for a stored copy that is gone or changed.
    #[cfg(test)]
    pub(in crate::app) fn missing(label: &str) -> Self {
        Self {
            label: label.into(),
            cause: Cause::Store(ReadErrorKind::Missing, None),
            detail: format!("{label} has changed or is missing. Attach the image again."),
        }
    }
    /// The answer of a device that couldn't be reached.
    #[cfg(test)]
    pub(super) fn unsent(label: &str) -> Self {
        Self {
            label: label.into(),
            cause: Cause::Device(Some("studio".into())),
            detail: "The connection was lost.".into(),
        }
    }
    /// Why, and what to do about it, as sentences that don't name the image.
    fn explanation(&self) -> String {
        let mut explanation = self.reason();
        if let Some(detail) = self.detail() {
            explanation.push_str(": ");
            explanation.push_str(detail.trim_end_matches('.'));
        }
        explanation.push('.');
        if let Some(recovery) = self.recovery() {
            explanation.push(' ');
            explanation.push_str(recovery);
            explanation.push('.');
        }
        explanation
    }
    /// The caption in place of a picture that couldn't be shown at all.
    pub(super) fn preview(&self) -> String {
        format!("Can't show {}. {}", self.label, self.explanation())
    }
    /// The caption beside a smaller preview drawn in place of the picture,
    /// whose full-size copy couldn't be read.
    fn full_size(&self) -> String {
        format!("Full-size copy unavailable. {}", self.explanation())
    }
}
/// A draft attachment's full-size pixels, for the viewer the composer's
/// tray opens: a managed image from its receipt, wherever it was staged; any
/// other image only from this device's own file. Decoding shares the
/// transcript's image budget.
pub(super) fn attachment_preview(attachment: &chat::Attachment) -> Loaded {
    if let Some(reference) = &attachment.reference {
        return managed_with_request(
            reference,
            crate::device::is_remote(),
            None,
            DecodeAdmission::Wait,
            crate::device_service::stored_image::read,
        );
    }
    if crate::device::is_remote() {
        return Loaded::Failed(super::IMAGE_ON_DEVICE.into());
    }
    if let Err(error) = chat::attachment_assets::validate(attachment) {
        return Loaded::Failed(error);
    }
    read_file(&attachment.path).map_or(Loaded::Unavailable, |bytes| {
        decode_handle(
            &bytes,
            budget(),
            None,
            chat::MAX_INLINE_IMAGE_BYTES,
            DecodeAdmission::Wait,
        )
    })
}
pub(super) fn managed_thumbnail(reference: &chat::ImageReference, bound: (u32, u32)) -> Viewed {
    managed_read(
        reference,
        crate::device::is_remote(),
        Some(bound),
        DecodeAdmission::Defer,
        crate::device_service::stored_image::read,
    )
    .map_or_else(Viewed::Unreadable, Viewed::Loaded)
}

#[derive(Clone)]
pub(super) struct Source {
    target: Target,
    origin: Origin,
    item: Arc<chat::Item>,
    fit: Fit,
    attempt: u64,
    wait: Option<Pressure>,
    /// The computer the pane is on, when that isn't the window's primary,
    /// whose files and store are the only ones this window reads.
    elsewhere: Option<String>,
}
impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target
            && self.elsewhere == other.elsewhere
            && self.origin == other.origin
            && Arc::ptr_eq(&self.item, &other.item)
            && self.fit == other.fit
            && self.attempt == other.attempt
            && self.wait == other.wait
    }
}
impl Eq for Source {}
impl std::hash::Hash for Source {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::any::TypeId::of::<Self>().hash(state);
        self.target.hash(state);
        self.origin.hash(state);
        Arc::as_ptr(&self.item).hash(state);
        self.fit.hash(state);
        self.attempt.hash(state);
        self.wait.hash(state);
        self.elsewhere.hash(state);
    }
}
fn stream(source: &Source) -> Pin<Box<dyn iced::futures::Stream<Item = Message> + Send>> {
    let source = source.clone();
    Box::pin(iced::futures::stream::once(async move {
        if let Some(on) = &source.elsewhere {
            let unreadable = Unreadable::elsewhere(&source.item, on);
            return action(Action::ImageLoaded(
                source.target,
                source.item,
                source.attempt,
                Viewed::Unreadable(unreadable),
            ));
        }
        if let Some(pressure) = source.wait {
            pressure.available().await;
        }
        let item = source.item.clone();
        let loaded =
            run_worker(move || load(&item, &source.origin, source.fit, DecodeAdmission::Defer))
                .await
                .unwrap_or(Viewed::Loaded(Loaded::Unavailable));
        action(Action::ImageLoaded(
            source.target,
            source.item,
            source.attempt,
            loaded,
        ))
    }))
}
/// Transcript previews and composer thumbnails share worker admission. A
/// cancelled subscription cannot release a slot while its blocking work runs.
pub(super) async fn worker(load: impl FnOnce() -> Loaded + Send + 'static) -> Loaded {
    run_worker(load).await.unwrap_or(Loaded::Unavailable)
}

/// Image reads and clipboard copies share worker admission with previews.
pub(super) async fn run_worker<T: Send + 'static>(
    load: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    static WORKERS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
        std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(2)));
    let permit = Arc::clone(&WORKERS)
        .acquire_owned()
        .await
        .expect("image workers remain open");
    start_file_worker("chat-image", permit, load)
        .map_err(|error| format!("Could not start image processing: {error}"))?
        .await
        .map_err(|error| format!("Image processing failed: {error}"))
}

/// A stalled filesystem may outlive its waiter. Keep the permit until the
/// actual work is done, without making executor shutdown wait for the disk.
pub(super) fn start_file_worker<T: Send + 'static>(
    name: &str,
    permit: tokio::sync::OwnedSemaphorePermit,
    load: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<tokio::sync::oneshot::Receiver<T>> {
    let (reply, received) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let result = load();
            drop(permit);
            let _ = reply.send(result);
        })?;
    Ok(received)
}

fn items(runtime: &Runtime) -> &[Arc<chat::Item>] {
    runtime
        .selected_subagent
        .as_deref()
        .and_then(|id| {
            runtime
                .snapshot
                .subagents
                .iter()
                .find(|agent| agent.id == id)
                .map(|agent| agent.items.as_slice())
        })
        .unwrap_or(&runtime.snapshot.items)
}
fn image_item<'a>(runtime: &'a Runtime, key: &str) -> Option<&'a Arc<chat::Item>> {
    items(runtime)
        .iter()
        .find(|item| super::is_picture(&item.content) && runtime.cache_key(item) == key)
}

fn recent(runtime: &Runtime) -> Vec<&Arc<chat::Item>> {
    items(runtime)
        .iter()
        .rev()
        .filter(|item| super::is_picture(&item.content))
        .take(RECENT_IMAGES)
        .collect()
}
/// One explicit request outranks the newest automatic candidates. Keeping
/// this interest bounded prevents browsing old images from pinning the whole
/// conversation, and one worker per transcript admits recent images in order.
fn interest(runtime: &Runtime) -> Vec<&Arc<chat::Item>> {
    if !runtime.visible.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let requested = runtime
        .preview_request
        .as_ref()
        .and_then(|row| runtime.action_item(row));
    // The requested picture's gallery comes next, in its own order.
    let gallery = requested.into_iter().flat_map(|_| {
        runtime
            .preview_gallery
            .iter()
            .filter_map(|row| runtime.action_item(row))
    });
    let explicit: Vec<_> = requested.into_iter().chain(gallery).collect();
    let recent = recent(runtime)
        .into_iter()
        .filter(|item| !explicit.iter().any(|chosen| Arc::ptr_eq(chosen, item)));
    explicit.iter().copied().chain(recent).collect()
}
fn retire(cached: &mut CachedItem, evicted: bool) {
    cached.image = None;
    cached.image_fit = None;
    cached.image_whole = false;
    cached.image_source = None;
    cached.image_wait = None;
    cached.image_evicted = evicted;
    cached.image_attempt = cached.image_attempt.wrapping_add(1);
}
impl Runtime {
    pub(super) fn dismiss_image_viewer(&mut self) {
        self.image_viewer = None;
        self.opening_attachment = None;
    }

    /// Opens `gallery` in this pane's viewer and supersedes any pending
    /// preview. `opener` is the control a key opened it from, as
    /// [`crate::interaction::key_pressed_control`] had it at that press.
    pub(super) fn show_image(&mut self, mut gallery: Gallery, opener: Option<iced::widget::Id>) {
        self.opening_attachment = None;
        if !self.is_visible() {
            gallery.suspend();
        }
        gallery.opener = opener;
        self.image_viewer = Some(gallery);
        // The transcript it covers isn't redrawn until it closes.
        self.figures.covered();
    }
}

/// The pane viewer covers the transcript its images came from, and keeps up
/// with the images that arrive or finish decoding in it. Once the pane shows
/// another transcript, such as a subagent's, the viewer no longer belongs
/// there.
///
/// It also runs whenever the transcript lets pixels go, so the viewer stops
/// holding them too.
pub(super) fn sync_viewer(runtime: &mut Runtime) {
    if let Some(mut gallery) = runtime.image_viewer.take()
        && gallery.transcript == runtime.selected_subagent
    {
        if !runtime.is_visible() {
            gallery.suspend();
        } else if !gallery.suspended {
            gallery.refresh(runtime);
        }
        runtime.image_viewer = Some(gallery);
    }
}
/// [`sync_viewer`] for a viewer of an answer's pictures, once more of the
/// answer is prepared or one of its pictures was looked for.
pub(super) fn sync_answer_viewer(runtime: &mut Runtime) {
    if runtime
        .image_viewer
        .as_ref()
        .is_some_and(|gallery| gallery.answer.is_some())
    {
        sync_viewer(runtime);
    }
}
/// Records that `runtime`'s pane is now `elsewhere`, on that computer
/// rather than the window's primary, or back on it, and has every image,
/// page preview and thumbnail read or refused under the other answer looked
/// at again. Reads still on their way are answered for an attempt no longer
/// asked.
pub(super) fn files_moved(runtime: &mut Runtime, elsewhere: Option<String>) {
    let away = elsewhere.is_some();
    runtime.files_elsewhere = elsewhere;
    // The viewer reads its pictures, and hands their paths to other apps,
    // from this computer, as does an attachment still opening into it.
    if away {
        runtime.dismiss_image_viewer();
    }
    // `@` suggestions listed this computer's checkout, or said they
    // couldn't; either answer is for the other device.
    runtime.file_suggestions.clear();
    let has_parent_images = runtime.cache.values().any(|cached| {
        cached.image_item.is_some() || cached.image_source.is_some() || cached.image.is_some()
    });
    if has_parent_images {
        for cached in runtime.cache.edit().values_mut() {
            if cached.image_item.is_none()
                && cached.image_source.is_none()
                && cached.image.is_none()
            {
                continue;
            }
            retire(cached, false);
            cached.image_unavailable = false;
            cached.image_unreadable = false;
            cached.image_error = None;
        }
    }
    for cached in runtime.child_cache.values_mut() {
        if cached.image_item.is_none() && cached.image_source.is_none() && cached.image.is_none() {
            continue;
        }
        retire(cached, false);
        cached.image_unavailable = false;
        cached.image_unreadable = false;
        cached.image_error = None;
    }
    runtime.thumbnails.forget();
    super::page_previews::forget(runtime);
    // Figures forget theirs as they find the pane's new answer.
    sync(runtime);
}

pub(super) fn sync(runtime: &mut Runtime) {
    figure::sync(runtime);
    super::page_previews::sync(runtime);
    if !runtime.visible.load(Ordering::Relaxed)
        || runtime
            .preview_request
            .as_ref()
            .is_some_and(|row| runtime.action_item(row).is_none())
    {
        runtime.preview_request = None;
    }
    if runtime.preview_request.is_none() {
        runtime.preview_gallery.clear();
    }
    let fits: HashMap<_, _> = interest(runtime)
        .into_iter()
        .map(|item| {
            let key = runtime.cache_key(item);
            (key.to_owned(), runtime.image_fit(key))
        })
        .collect();
    let parent = runtime.selected_subagent.is_none();
    let sync_entry = |active: bool, id: &String, cached: &mut CachedItem| {
        if cached.image_item.is_none() && cached.image_source.is_none() && cached.image.is_none() {
            return;
        }
        let Some(&fit) = fits.get(id).filter(|_| active) else {
            retire(cached, false);
            return;
        };
        // A read started before any fit was chosen is at the size of a
        // picture alone, as `subscriptions` reads it.
        let read_at = cached.image_fit.replace(fit).unwrap_or(Fit::Alone);
        // A small picture already read whole is the same at any fit it fits.
        let kept = cached.image_source.is_none()
            && cached.image_whole
            && cached.image_size.is_some_and(|size| fit.holds(size));
        if read_at != fit && !kept {
            // A picture joined by another becomes a tile, and one left alone
            // grows back: read it again at its new size, showing the old
            // pixels until the new ones arrive.
            if cached.image.is_some() || cached.image_source.is_some() {
                cached.image_source = cached.image_item.clone();
                cached.image_wait = None;
                cached.image_attempt = cached.image_attempt.wrapping_add(1);
                return;
            }
        }
        if cached.image.is_none()
            && cached.image_source.is_none()
            && !cached.image_unavailable
            && !cached.image_evicted
        {
            cached.image_source = cached.image_item.clone();
            cached.image_attempt = cached.image_attempt.wrapping_add(1);
        }
    };
    let parent_needs_sync = runtime.cache.iter().any(|(id, cached)| {
        if cached.image_item.is_none() && cached.image_source.is_none() && cached.image.is_none() {
            return false;
        }
        let Some(&fit) = fits.get(id).filter(|_| parent) else {
            return true;
        };
        if cached.image_fit != Some(fit) {
            return true;
        }
        cached.image.is_none()
            && cached.image_source.is_none()
            && !cached.image_unavailable
            && !cached.image_evicted
    });
    if parent_needs_sync {
        for (id, cached) in runtime.cache.edit().iter_mut() {
            sync_entry(parent, id, cached);
        }
    }
    for (id, cached) in runtime.child_cache.iter_mut() {
        sync_entry(!parent, id, cached);
    }
    // After retiring what the transcript no longer wants, so the viewer
    // doesn't keep those pixels until the next sync.
    sync_viewer(runtime);
}
pub(super) fn request(runtime: &mut Runtime, id: &str) {
    if !runtime.visible.load(Ordering::Relaxed) {
        return;
    }
    let Some(item) = image_item(runtime, id).cloned() else {
        return;
    };
    if !runtime.presentation_cache().contains_key(id) {
        return;
    }
    runtime.preview_request = Some(runtime.row_target(&item));
    // At most as many beside it as the newest pictures, nearest first.
    let gallery: Vec<_> = {
        let run = runtime.image_run(id);
        let at = run
            .iter()
            .position(|item| runtime.cache_key(item) == id)
            .unwrap_or(0);
        let mut nearest: Vec<_> = run
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != at)
            .collect();
        nearest.sort_by_key(|(index, _)| index.abs_diff(at));
        nearest
            .into_iter()
            .take(RECENT_IMAGES)
            .map(|(_, item)| (runtime.cache_key(item).to_owned(), runtime.row_target(item)))
            .collect()
    };
    for (member, _) in &gallery {
        // Pictures set aside for newer ones are wanted again.
        if let Some(cached) = runtime.presentation_cache_mut().get_mut(member)
            && cached.image.is_none()
        {
            cached.image_evicted = false;
        }
    }
    runtime.preview_gallery = gallery.into_iter().map(|(_, row)| row).collect();
    if let Some(cached) = runtime.presentation_cache_mut().get_mut(id) {
        cached.image_item = Some(item.clone());
        if cached.image.is_none() {
            cached.image_source = Some(item);
        }
        cached.image_attempt = cached.image_attempt.wrapping_add(1);
        cached.image_wait = None;
        cached.image_evicted = false;
        cached.image_unavailable = false;
        cached.image_unreadable = false;
        cached.image_error = None;
    }
    sync(runtime);
}
fn pixel_bytes(cached: &CachedItem) -> usize {
    cached.image.as_ref().map_or(0, handle_bytes)
}
fn handle_bytes(handle: &iced::widget::image::Handle) -> usize {
    match handle {
        iced::widget::image::Handle::Rgba { pixels, .. } => pixels.as_ref().len(),
        _ => 0,
    }
}
/// Has the previews of `panes` make room for a picture the reader asked for,
/// until `missing` bytes are free: first those scrolled out of view in any
/// pane, then those on screen, each pane after the one before it. Returns how
/// many bytes are still missing.
pub(super) fn make_room<'a>(
    panes: impl IntoIterator<Item = &'a mut Runtime>,
    mut missing: usize,
) -> usize {
    let mut panes: Vec<_> = panes.into_iter().collect();
    for on_screen in [false, true] {
        for runtime in &mut panes {
            if missing == 0 {
                return 0;
            }
            missing = evict_ready(runtime, missing, on_screen);
        }
    }
    missing
}
/// Retire the oldest application owners, of those `on_screen` or of the others,
/// only until the requested admission can fit. Retained trees may still hold
/// those bytes; the waiter observes the actual semaphore rather than treating
/// this estimate as released capacity.
fn evict_ready(runtime: &mut Runtime, mut missing: usize, on_screen: bool) -> usize {
    let reading = runtime
        .scroll_memory
        .reading_rows(runtime.selected_subagent.as_deref());
    let order: Vec<_> = interest(runtime)
        .into_iter()
        .filter(|item| reading.contains(&item.id) == on_screen)
        .map(|item| runtime.cache_key(item).to_owned())
        .collect();
    let mut evicted = false;
    for id in order.iter().rev() {
        if missing == 0 {
            break;
        }
        if let Some(cached) = runtime.presentation_cache_mut().get_mut(id)
            && cached.image.is_some()
        {
            missing = missing.saturating_sub(pixel_bytes(cached));
            retire(cached, true);
            evicted = true;
        }
    }
    if evicted {
        sync_viewer(runtime);
    }
    missing
}
pub(super) fn complete(
    runtime: &mut Runtime,
    item: &Arc<chat::Item>,
    attempt: u64,
    loaded: impl Into<Viewed>,
) -> Option<usize> {
    let (loaded, unreadable, passing) = match loaded.into() {
        Viewed::Loaded(loaded) => (loaded, false, false),
        Viewed::Unreadable(unreadable) => (
            Loaded::Failed(unreadable.preview()),
            true,
            unreadable.passing(),
        ),
    };
    let interested = interest(runtime);
    if !interested
        .iter()
        .any(|current| current.id == item.id && current.content == item.content)
    {
        return None;
    }
    let order: Vec<_> = interested
        .into_iter()
        .map(|item| runtime.cache_key(item).to_owned())
        .collect();
    // The cache may retain an equivalent new publication of the image.
    // Resolve its exact admitted decoder source before applying a result.
    let key = order.iter().find(|key| {
        runtime
            .presentation_cache()
            .get(*key)
            .is_some_and(|cached| {
                cached
                    .image_source
                    .as_ref()
                    .is_some_and(|source| Arc::ptr_eq(source, item))
            })
    })?;
    let priority = order.iter().position(|id| id == key)?;
    let cached = runtime.presentation_cache().get(key)?;
    if cached.image_attempt != attempt
        || cached
            .image_source
            .as_ref()
            .is_none_or(|source| !Arc::ptr_eq(source, item))
        || cached
            .image_item
            .as_ref()
            .is_some_and(|current| current.content != item.content)
    {
        return None;
    }
    let explicit = runtime
        .preview_request
        .as_ref()
        .and_then(|row| runtime.action_item(row))
        .is_some_and(|item| runtime.cache_key(item) == key);
    if let Loaded::Deferred(pressure) = loaded {
        if cached.image.is_some() {
            // Reading a shown picture again at another size waits for the
            // memory without displacing anything; the pixels it has are
            // still the right picture meanwhile.
            let cached = runtime.presentation_cache_mut().get_mut(key).unwrap();
            cached.image_wait = Some(pressure);
            cached.image_attempt = cached.image_attempt.wrapping_add(1);
            return None;
        }
        let mut missing = pressure.missing();
        let mut evicted = false;
        if pressure.retained() {
            for id in order[priority + 1..].iter().rev() {
                if missing == 0 {
                    break;
                }
                if let Some(cached) = runtime.presentation_cache_mut().get_mut(id)
                    && cached.image.is_some()
                {
                    missing = missing.saturating_sub(pixel_bytes(cached));
                    retire(cached, true);
                    evicted = true;
                }
            }
        }
        let cached = runtime.presentation_cache_mut().get_mut(key).unwrap();
        if !pressure.retained() || explicit || evicted || cached.image_wait.is_some() {
            cached.image_wait = Some(pressure);
            cached.image_attempt = cached.image_attempt.wrapping_add(1);
        } else {
            // Lower-priority automatic candidates cannot displace the images
            // already admitted. They stay available through Load preview.
            retire(cached, true);
        }
        let waiting = explicit
            && missing > 0
            && cached
                .image_wait
                .as_ref()
                .is_some_and(|wait| wait.retained());
        if evicted {
            sync_viewer(runtime);
        }
        return waiting.then_some(missing);
    }
    let cached = runtime.presentation_cache_mut().get_mut(key).unwrap();
    cached.image_source = None;
    cached.image_wait = None;
    cached.image_unavailable = matches!(loaded, Loaded::Unavailable | Loaded::Failed(_));
    cached.image_unreadable = unreadable;
    cached.image_passing = passing;
    cached.image_error = match &loaded {
        Loaded::Failed(error) => Some(error.clone()),
        _ => None,
    };
    cached.image = match loaded {
        Loaded::Ready(handle) => Some(handle),
        _ => None,
    };
    cached.image_size = cached.image.as_ref().and_then(pixel_size);
    let fit = cached.image_fit.unwrap_or(Fit::Alone);
    cached.image_whole = cached.image_size.is_some_and(|size| fit.holds(size));
    sync_viewer(runtime);
    None
}
fn pixel_size(handle: &iced::widget::image::Handle) -> Option<(u32, u32)> {
    match handle {
        iced::widget::image::Handle::Rgba { width, height, .. } => Some((*width, *height)),
        _ => None,
    }
}
/// The reads of `runtime`'s transcript images. A pane `elsewhere`, on
/// another device than the window's primary, reads none and says why.
pub(super) fn subscriptions(
    runtime: &Runtime,
    elsewhere: Option<&str>,
) -> Vec<Subscription<Message>> {
    let resume = runtime
        .image_viewer
        .as_ref()
        .filter(|gallery| runtime.is_visible() && gallery.suspended)
        .map(|gallery| Subscription::run_with((runtime.target, gallery.serial), resume_viewer));
    interest(runtime)
        .into_iter()
        .find_map(|item| {
            let cached = runtime.presentation_cache().get(runtime.cache_key(item))?;
            let source = cached.image_source.as_ref()?;
            Some(Subscription::run_with(
                Source {
                    target: runtime.target,
                    origin: Origin::of(runtime),
                    item: source.clone(),
                    fit: cached.image_fit.unwrap_or(Fit::Alone),
                    attempt: cached.image_attempt,
                    wait: cached.image_wait.clone(),
                    elsewhere: elsewhere.map(str::to_owned),
                },
                stream,
            ))
        })
        .into_iter()
        .chain(resume)
        .collect()
}

fn resume_viewer(
    (target, serial): &(Target, u64),
) -> iced::futures::stream::Once<std::future::Ready<Message>> {
    iced::futures::stream::once(std::future::ready(action(Action::ResumeImageViewer(
        *target, *serial,
    ))))
}

struct Entry {
    id: String,
    /// The mounted image this entry may borrow previews from.
    row: Option<RowTarget>,
    /// The app's own stored image this picture is, read only through its
    /// receipt. Its path is then a hint that authorizes nothing.
    stored: Option<chat::ImageReference>,
    path: String,
    label: String,
    /// The transcript's preview, drawn until the whole picture is read.
    preview: Option<iced::widget::image::Handle>,
    /// Every pixel, read while the entry is shown.
    full: Option<iced::widget::image::Handle>,
    /// GPU-safe tile grid when `full` exceeds one atlas tile (`> IMAGE_TILE_SIZE`).
    full_tiled: Option<cagents_ui_kit::image_surface::TiledImage>,
    /// Why the whole picture could not be read.
    error: Option<String>,
    /// Why the app's stored copy of it couldn't be read, as its last whole
    /// read found. Kept while a read tries again, so another app isn't
    /// offered a copy that may not be there until the read says it is.
    unreadable: Option<Unreadable>,
    /// The item the whole picture is read from; a device file is opened
    /// whole already.
    source: Option<Arc<chat::Item>>,
    /// Where an attachment or an answer's picture, which has no item of its
    /// own, is read from.
    reload: Option<ViewerSource>,
}
impl Entry {
    /// The viewer's entry for `item`, the picture at `position` of its
    /// gallery, borrowing the transcript's preview of it. A preview already
    /// holding every pixel is not read again.
    fn of(runtime: &Runtime, item: &Arc<chat::Item>, position: usize) -> Option<Self> {
        if !super::is_picture(&item.content) {
            return None;
        }
        let ItemContent::Image {
            path, reference, ..
        } = &item.content
        else {
            return None;
        };
        let cached = runtime.presentation_cache().get(runtime.cache_key(item));
        let preview = cached.and_then(|cached| cached.image.clone());
        let whole = preview.is_some() && cached.is_some_and(|cached| cached.image_whole);
        let full = preview.clone().filter(|_| whole);
        let full_tiled = full.as_ref().and_then(tiled_if_large);
        Some(Self {
            id: runtime.cache_key(item).to_owned(),
            row: Some(runtime.row_target(item)),
            stored: reference.clone(),
            path: if Path::new(path).is_absolute() || path.starts_with("data:image/") {
                path.clone()
            } else {
                runtime
                    .session
                    .launch
                    .recipe
                    .working_directory
                    .join(path)
                    .to_string_lossy()
                    .into_owned()
            },
            label: tiles::label(&item.content, position + 1),
            full,
            full_tiled,
            preview,
            error: None,
            unreadable: None,
            source: Some(item.clone()),
            reload: None,
        })
    }
    /// The file at `path`, on `device` or this computer, without its pixels.
    fn file(path: &Path, device: Option<&str>) -> Self {
        Self {
            id: "file".into(),
            row: None,
            stored: None,
            // Keep non-UTF8 filenames and literal URL characters exact.
            path: Url::from_file_path(path)
                .map(|url| url.to_string())
                .unwrap_or_default(),
            label: format!("{} · {}", device.unwrap_or("This computer"), path.display()),
            preview: None,
            full: None,
            full_tiled: None,
            error: None,
            unreadable: None,
            source: None,
            reload: None,
        }
    }
    /// A picture an answer shows from the file at `path`, without its pixels.
    fn figure(path: PathBuf, origin: Origin) -> Self {
        let mut entry = Self::file(&path, origin.device.as_deref());
        entry.reload = Some(ViewerSource::File(path, origin));
        entry
    }
    /// A picture an answer shows from the conversation's repository at a
    /// commit, without its pixels. Its source is its address, `url`.
    fn committed(
        url: &str,
        picture: crate::chat_pictures::CommittedPicture,
        origin: Origin,
    ) -> Self {
        let mut entry = Self::file(Path::new(""), None);
        entry.path = url.to_owned();
        entry.label = picture.name().to_owned();
        entry.reload = Some(ViewerSource::Committed(picture, origin));
        entry
    }
    /// The entry's literal file path, for Copy image path. Managed snapshot
    /// paths are non-authority hints and inline data has no path.
    fn file_path(&self) -> Option<String> {
        if self.stored.is_some() {
            return None;
        }
        clipboard::local_file(&self.path).map(|path| path.to_string_lossy().into_owned())
    }
    /// The pixels drawn for the entry now.
    fn shown(&self) -> Option<&iced::widget::image::Handle> {
        self.full.as_ref().or(self.preview.as_ref())
    }

    fn set_full(&mut self, full: Option<iced::widget::image::Handle>) {
        self.full_tiled = full.as_ref().and_then(tiled_if_large);
        self.full = full;
    }
}

fn tiled_if_large(
    handle: &iced::widget::image::Handle,
) -> Option<cagents_ui_kit::image_surface::TiledImage> {
    cagents_ui_kit::image_surface::TiledImage::from_handle(handle).filter(|tiled| tiled.is_tiled())
}
#[derive(Clone)]
enum ViewerSource {
    Transcript(Arc<chat::Item>, Origin),
    Attachment(chat::Attachment),
    File(PathBuf, Origin),
    /// A picture at a commit, in the repository its conversation is in.
    Committed(crate::chat_pictures::CommittedPicture, Origin),
}

impl ViewerSource {
    fn read(&self) -> Viewed {
        match self {
            Self::Transcript(item, origin) => load(item, origin, Fit::Full, DecodeAdmission::Wait),
            Self::Attachment(attachment) => match &attachment.reference {
                Some(reference) => managed_read(
                    reference,
                    crate::device::is_remote(),
                    Fit::Full.bound(),
                    DecodeAdmission::Wait,
                    crate::device_service::stored_image::read,
                )
                .map_or_else(Viewed::Unreadable, Viewed::Loaded),
                None => attachment_preview(attachment).into(),
            },
            Self::File(path, origin) => load_file_with_request(
                path,
                origin,
                Fit::Full,
                DecodeAdmission::Wait,
                crate::device_service::request,
            )
            .into(),
            Self::Committed(picture, origin) => {
                let loaded = match picture.read(&origin.root, chat::MAX_INLINE_IMAGE_BYTES) {
                    Ok(bytes) => decode_handle(
                        &bytes,
                        budget(),
                        Fit::Full.bound(),
                        chat::MAX_INLINE_IMAGE_BYTES,
                        DecodeAdmission::Wait,
                    ),
                    Err(_) => Loaded::Unavailable,
                };
                loaded.into()
            }
        }
    }
}

/// What the viewer's read of a whole picture found.
#[derive(Clone)]
pub enum Viewed {
    /// Its pixels, or why they couldn't be drawn.
    Loaded(Loaded),
    /// The app's stored copy of it couldn't be read.
    Unreadable(Unreadable),
}

impl From<Loaded> for Viewed {
    fn from(loaded: Loaded) -> Self {
        Self::Loaded(loaded)
    }
}

/// How long the viewer waits for the memory a whole picture needs once
/// previews have made room. What they held is free within a frame or two and
/// another picture's decoding within seconds.
const FULL_SIZE_WAIT: Duration = Duration::from_secs(10);

/// Waits until `give_up` for the memory `pressure` names, as
/// [`Pressure::freed`] does. What is still missing then is returned.
async fn freed_by(give_up: tokio::time::Instant, pressure: Pressure) -> Result<(), Pressure> {
    tokio::time::timeout_at(give_up, pressure.clone().freed())
        .await
        .unwrap_or(Err(pressure))
}

fn next_viewer_serial() -> u64 {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    SERIAL.fetch_add(1, Ordering::Relaxed)
}

/// A viewer's read of its picture, stopped when this is dropped.
struct Reading {
    _task: iced::task::Handle,
    /// The memory it waits for, until enough was given back for it.
    lacking: Option<Pressure>,
    /// When it stops waiting for memory, however often it is asked for again;
    /// none until it was short of it.
    give_up: Option<tokio::time::Instant>,
}

pub(in crate::app) struct Gallery {
    entries: Vec<Entry>,
    selected: usize,
    remote: bool,
    pub(super) reset: u64,
    geometry: canvas::Geometry,
    /// The subagent whose transcript the images came from, `None` for the
    /// conversation's own. A pane viewer belongs to that transcript and
    /// closes when the pane shows another ([`sync`]).
    transcript: Option<String>,
    /// Whether the images are the transcript's own, rather than a draft's,
    /// an answer's or a device's.
    from_transcript: bool,
    /// Where the conversation's pictures are read from.
    origin: Option<Origin>,
    /// The pending read or reveal ticket. Zero accepts no completion.
    serial: u64,
    /// The read of the shown entry's whole picture, stopped with the gallery.
    reading: Option<Reading>,
    /// The answer the images are shown by, when they are one's.
    answer: Option<figure::Answer>,
    suspended: bool,
    /// What in a pane's viewer has the keyboard, as it was last heard to.
    keyboard: Option<ViewerFocus>,
    /// The control a key opened it from, where closing it with a key takes
    /// the keyboard back to.
    opener: Option<iced::widget::Id>,
}
impl Gallery {
    pub(in crate::app) fn file(
        path: PathBuf,
        device: Option<&str>,
        handle: iced::widget::image::Handle,
    ) -> Self {
        let mut entry = Entry::file(&path, device);
        entry.set_full(Some(handle));
        Self {
            entries: vec![entry],
            selected: 0,
            remote: device.is_some(),
            reset: 0,
            geometry: Default::default(),
            transcript: None,
            from_transcript: false,
            origin: None,
            serial: 0,
            reading: None,
            answer: None,
            suspended: false,
            keyboard: None,
            opener: None,
        }
    }
    /// The pictures of one answer in this transcript, opened at the one at
    /// `selected`, which `handle` holds. The others hold no pixels until they
    /// are shown.
    fn answer(
        transcript: Option<String>,
        answer: figure::Answer,
        origin: &Origin,
        mut entries: Vec<Entry>,
        selected: usize,
        handle: iced::widget::image::Handle,
    ) -> Self {
        entries[selected].set_full(Some(handle));
        Self {
            entries,
            selected,
            remote: origin.device.is_some(),
            reset: 0,
            geometry: Default::default(),
            transcript,
            from_transcript: false,
            origin: None,
            serial: 0,
            reading: None,
            answer: Some(answer),
            suspended: false,
            keyboard: None,
            opener: None,
        }
    }

    /// An image the draft holds, opened from the composer's tray over the
    /// transcript the pane shows (`transcript`, as [`Self::new`] records it).
    /// Its path is the draft's, never handed to another application.
    pub(in crate::app) fn attachment(
        transcript: Option<String>,
        attachment: chat::Attachment,
        handle: iced::widget::image::Handle,
    ) -> Self {
        Self {
            entries: vec![Entry {
                id: "attachment".into(),
                row: None,
                stored: attachment.reference.clone(),
                path: String::new(),
                label: attachment.label(),
                preview: None,
                full_tiled: tiled_if_large(&handle),
                full: Some(handle),
                error: None,
                unreadable: None,
                source: None,
                reload: Some(ViewerSource::Attachment(attachment)),
            }],
            selected: 0,
            remote: crate::device::is_remote(),
            reset: 0,
            geometry: Default::default(),
            transcript,
            from_transcript: false,
            origin: None,
            serial: 0,
            reading: None,
            answer: None,
            suspended: false,
            keyboard: None,
            opener: None,
        }
    }
    /// The gallery the picture `id` names is drawn in, opened at it. Its
    /// pictures are the ones beside it in the transcript, which is what the
    /// reader means by "the next one".
    pub(super) fn new(runtime: &Runtime, id: &str) -> Option<Self> {
        let pictures = runtime.image_run(id);
        let selected = pictures
            .iter()
            .position(|item| runtime.cache_key(item) == id)?;
        Self::of(runtime, &pictures, selected)
    }
    /// The viewer over `pictures`, a gallery of the transcript, opened at the
    /// one at `selected`. Every way of opening a transcript picture comes here.
    pub(super) fn of(
        runtime: &Runtime,
        pictures: &[&Arc<chat::Item>],
        selected: usize,
    ) -> Option<Self> {
        let id = runtime.cache_key(pictures.get(selected)?);
        let entries: Vec<_> = pictures
            .iter()
            .enumerate()
            .filter_map(|(position, item)| Entry::of(runtime, item, position))
            .collect();
        let selected = entries.iter().position(|entry| entry.id == id)?;
        Some(Self {
            entries,
            selected,
            remote: crate::device::is_remote(),
            reset: 0,
            geometry: Default::default(),
            transcript: runtime.selected_subagent.clone(),
            from_transcript: true,
            origin: Some(Origin::of(runtime)),
            serial: 0,
            reading: None,
            answer: None,
            suspended: false,
            keyboard: None,
            opener: None,
        })
    }
    /// The items of the transcript `runtime` shows, `None` when the selected
    /// subagent's is gone.
    fn transcript(runtime: &Runtime) -> Option<&[Arc<chat::Item>]> {
        Some(match runtime.selected_subagent.as_deref() {
            Some(agent) => {
                &runtime
                    .snapshot
                    .subagents
                    .iter()
                    .find(|a| a.id == agent)?
                    .items
            }
            None => &runtime.snapshot.items,
        })
    }
    /// Brings a viewer of the transcript's pictures up to date with it, so a
    /// picture that joins the gallery while it is open, such as one more a
    /// streaming Read returns, can be browsed to.
    ///
    /// The other pictures borrow the transcript's previews, so the viewer
    /// holds no more than the transcript does beyond the picture it shows:
    /// one the transcript let go is read again whole when it is shown. The
    /// shown picture keeps its pixels and zoom, and its place in its gallery
    /// once newer items page it out of the transcript.
    fn refresh(&mut self, runtime: &Runtime) {
        if self.answer.is_some() {
            self.refresh_answer(runtime);
            return;
        }
        if !self.from_transcript {
            return;
        }
        if Self::transcript(runtime).is_none_or(<[_]>::is_empty) {
            return;
        }
        let mut old: Vec<_> = std::mem::take(&mut self.entries)
            .into_iter()
            .map(Some)
            .collect();
        // A stored image found unreadable stays withheld from other apps
        // when its entry is rebuilt, even from the transcript's whole
        // preview, until a read of its stored copy says otherwise.
        let unreadable: Vec<_> = old
            .iter()
            .flatten()
            .filter_map(|entry| Some((entry.stored.clone()?, entry.unreadable.clone()?)))
            .collect();
        let mut shown = old[self.selected].take();
        let run_for = |entry: &Entry| {
            entry
                .row
                .as_ref()
                .and_then(|row| runtime.action_item(row))
                .map_or_else(Vec::new, |item| runtime.image_run(runtime.cache_key(item)))
        };
        let mut entries = Vec::with_capacity(old.len());
        let run = shown.as_ref().map_or_else(Vec::new, run_for);
        if run.is_empty() {
            // The shown picture was paged out of the transcript. It keeps its
            // place among what remains of its gallery, which still takes the
            // pictures that join it.
            let rest = old
                .iter()
                .flatten()
                .map(run_for)
                .find(|run| !run.is_empty())
                .unwrap_or_default();
            let before = rest
                .iter()
                .filter(|item| {
                    old[..self.selected].iter().flatten().any(|entry| {
                        entry
                            .row
                            .as_ref()
                            .is_some_and(|row| runtime.owns_row(row, item))
                    })
                })
                .count();
            for (index, item) in rest.into_iter().enumerate() {
                if index == before {
                    self.selected = entries.len();
                    entries.extend(shown.take());
                }
                entries.extend(Entry::of(runtime, item, entries.len()));
            }
            if let Some(entry) = shown.take() {
                self.selected = entries.len();
                entries.push(entry);
            }
        } else {
            for (position, item) in run.into_iter().enumerate() {
                if shown
                    .as_ref()
                    .and_then(|entry| entry.row.as_ref())
                    .is_some_and(|row| runtime.owns_row(row, item))
                {
                    self.selected = entries.len();
                    let mut entry = shown.take();
                    // A picture shown while it was still decoding takes the
                    // transcript's preview once there is one, and keeps its
                    // place and any whole read under way.
                    if let Some(entry) = entry.as_mut().filter(|entry| entry.preview.is_none())
                        && let Some(fresh) = Entry::of(runtime, item, position)
                    {
                        entry.preview = fresh.preview;
                        if entry.full.is_none() {
                            entry.set_full(fresh.full);
                        }
                    }
                    entries.extend(entry);
                } else {
                    entries.extend(Entry::of(runtime, item, position));
                }
            }
        }
        for entry in &mut entries {
            if entry.unreadable.is_none()
                && let Some(stored) = &entry.stored
            {
                entry.unreadable = unreadable
                    .iter()
                    .find(|(reference, _)| reference == stored)
                    .map(|(_, unreadable)| unreadable.clone());
            }
        }
        self.entries = entries;
    }
    /// Brings a viewer of an answer's pictures up to date with the ones it
    /// shows now. The shown picture keeps its pixels, its zoom and any read
    /// under way, and its place among the others even once the answer no
    /// longer shows it; the others hold nothing until they are shown.
    fn refresh_answer(&mut self, runtime: &Runtime) {
        let refreshed = self.answer.as_mut().map(|answer| answer.refreshed(runtime));
        let Some(mut entries) = refreshed.flatten() else {
            return;
        };
        let mut old = std::mem::take(&mut self.entries);
        let shown = old.remove(self.selected);
        let place = |known: &Entry| entries.iter().position(|entry| entry.path == known.path);
        if let Some(at) = place(&shown) {
            self.selected = at;
            entries[at] = shown;
        } else {
            let before = old[..self.selected].iter().rev().find_map(place);
            self.selected = before.map_or(0, |at| at + 1);
            entries.insert(self.selected, shown);
        }
        self.entries = entries;
    }
    /// The pixels of the shown picture that the viewer holds.
    fn shown_pixels(&self) -> Option<iced::advanced::image::Id> {
        self.entries[self.selected]
            .shown()
            .map(|handle| handle.id())
    }
    /// Its entries for the stored image `reference` names offer it to
    /// another app again, or no longer do, for `unreadable`'s reason.
    fn readable(&mut self, reference: &chat::ImageReference, unreadable: Option<&Unreadable>) {
        for entry in &mut self.entries {
            if entry.stored.as_ref() == Some(reference) {
                entry.unreadable = unreadable.cloned();
            }
        }
    }
    /// Keep the source and selection while returning the pane's pixel budget.
    fn suspend(&mut self) {
        if self.suspended {
            return;
        }
        self.suspended = true;
        self.serial = next_viewer_serial();
        self.reading = None;
        for entry in &mut self.entries {
            entry.preview = None;
            entry.set_full(None);
            entry.error = None;
        }
    }

    fn resume(&mut self, serial: u64, visible: bool) -> bool {
        if !self.suspended || self.serial != serial {
            return false;
        }
        if !visible {
            // A reveal can be followed by a hide in the same update batch.
            // The one-shot subscription has answered, so the next reveal
            // needs a fresh subscription identity.
            self.serial = next_viewer_serial();
            return false;
        }
        self.suspended = false;
        self.serial = 0;
        true
    }

    /// Read the whole of the shown picture, unless it is already. The viewer
    /// `host` shows is told when it is, or that the read waits for memory, so
    /// previews can make room for it.
    pub(in crate::app) fn read(&mut self, host: ViewerHost) -> Task<Message> {
        self.read_whole(host, None)
    }
    /// The memory its read waits for, until enough was given back for it.
    fn lacking(&self) -> Option<&Pressure> {
        self.reading.as_ref()?.lacking.as_ref()
    }
    /// Whether its read has waited as long as it does for memory. The reader
    /// asked for the picture, but another viewer may hold that memory for as
    /// long as it is open.
    fn gave_up(&self) -> bool {
        self.reading
            .as_ref()
            .and_then(|reading| reading.give_up)
            .is_some_and(|give_up| tokio::time::Instant::now() >= give_up)
    }
    /// Has the read under way wait for memory no longer.
    #[cfg(test)]
    pub(in crate::app) fn wait_no_longer(&mut self) {
        let reading = self.reading.as_mut().expect("a read under way");
        assert!(reading.give_up.is_some(), "a read short of memory");
        reading.give_up = Some(tokio::time::Instant::now());
    }
    /// [`Self::read`], once the memory `wait` names is free.
    fn read_whole(&mut self, host: ViewerHost, wait: Option<Pressure>) -> Task<Message> {
        let entry = &self.entries[self.selected];
        // Pixels a stored copy found unreadable came with are read again,
        // so Open can be offered again once the copy is back.
        let whole = entry.full.is_some() && entry.unreadable.is_none();
        if self.suspended || whole || entry.error.is_some() {
            return Task::none();
        }
        let Some(source) = self.source() else {
            return Task::none();
        };
        let serial = next_viewer_serial();
        self.serial = serial;
        let id = entry.id.clone();
        let lacking = wait.clone().filter(Pressure::retained);
        // A wait that goes on for more memory ends when it would have.
        let wait = wait.map(|pressure| {
            let since = self.reading.as_ref().and_then(|reading| reading.give_up);
            let give_up = since.unwrap_or_else(|| tokio::time::Instant::now() + FULL_SIZE_WAIT);
            (give_up, pressure)
        });
        let give_up = wait.as_ref().map(|(give_up, _)| *give_up);
        let (task, handle) = cosmic::task::future(async move {
            // Previews make what room they can. Another read can still take
            // it first, and they are then asked again.
            if let Some((give_up, pressure)) = wait
                && let Err(pressure) = freed_by(give_up, pressure).await
            {
                let deferred = Viewed::Loaded(Loaded::Deferred(pressure));
                return action(Action::ViewerLoaded(host, serial, id, deferred));
            }
            let loaded = run_worker(move || source.read())
                .await
                .unwrap_or(Viewed::Loaded(Loaded::Unavailable));
            action(Action::ViewerLoaded(host, serial, id, loaded))
        })
        .abortable();
        self.reading = Some(Reading {
            _task: handle.abort_on_drop(),
            lacking,
            give_up,
        });
        task
    }
    /// Where the shown picture's whole pixels are read from, if anywhere.
    fn source(&self) -> Option<ViewerSource> {
        let entry = &self.entries[self.selected];
        if let Some(source) = &entry.reload {
            Some(source.clone())
        } else if let (Some(item), Some(origin)) = (&entry.source, &self.origin) {
            Some(ViewerSource::Transcript(item.clone(), origin.clone()))
        } else {
            None
        }
    }
    /// Reads the shown picture again, here and now, as [`Self::read`] does
    /// on a worker.
    #[cfg(test)]
    pub(in crate::app) fn read_again_here(&mut self) {
        let entry = &mut self.entries[self.selected];
        entry.set_full(None);
        entry.error = None;
        let viewed = self.source().expect("a picture to read").read();
        self.serial = next_viewer_serial();
        let id = self.entries[self.selected].id.clone();
        self.loaded(self.serial, &id, viewed);
    }
    /// The serial and entry a read for the shown picture reports with.
    #[cfg(test)]
    pub(in crate::app) fn awaiting(&self) -> (u64, String) {
        (self.serial, self.entries[self.selected].id.clone())
    }
    /// Whether the read of the entry `id`, as this gallery opened `serial`,
    /// is for the picture it shows now: one it has moved on from is not kept.
    fn awaits(&self, serial: u64, id: &str) -> bool {
        !self.suspended
            && serial != 0
            && serial == self.serial
            && self.entries[self.selected].id == id
    }
    /// The whole picture of the entry `id`, read for this gallery.
    pub(in crate::app) fn loaded(&mut self, serial: u64, id: &str, loaded: impl Into<Viewed>) {
        if !self.awaits(serial, id) {
            return;
        }
        self.reading = None;
        let entry = &mut self.entries[self.selected];
        match loaded.into() {
            Viewed::Loaded(loaded) => {
                // Its bytes were read, whether or not they could be drawn; a
                // read that never finished says nothing of them.
                if !matches!(loaded, Loaded::Unavailable) {
                    entry.unreadable = None;
                }
                match loaded {
                    Loaded::Ready(handle) => entry.set_full(Some(handle)),
                    Loaded::Failed(error) => entry.error = Some(error),
                    Loaded::Deferred(_) => {
                        entry.error = Some(
                            if entry.preview.is_some() {
                                "Full-size copy unavailable. Other images are using the memory it needs. Close some, then open this one again."
                            } else {
                                "Other images are using the memory this one needs. Close some, then open it again."
                            }
                            .into(),
                        );
                    }
                    Loaded::Unavailable => {
                        entry.error = Some("This image could not be read at full size.".into());
                    }
                }
            }
            Viewed::Unreadable(unreadable) => {
                // The transcript's preview stays drawn; only its full size
                // is missing.
                entry.error = Some(if entry.preview.is_some() {
                    unreadable.full_size()
                } else {
                    unreadable.preview()
                });
                entry.unreadable = Some(unreadable);
            }
        }
    }
    /// The shown picture's place in the gallery and how many it holds, as
    /// the toolbar counts them from one.
    #[cfg(test)]
    pub(in crate::app) fn position(&self) -> (usize, usize) {
        (self.selected + 1, self.entries.len())
    }
    pub(in crate::app) fn next(&mut self, host: ViewerHost, forward: bool) -> Task<Message> {
        // A lone picture has nowhere to go; moving "to" it again would drop
        // its pixels and the reader's zoom only to read it back.
        if self.suspended || self.entries.len() < 2 {
            return Task::none();
        }
        // Only the shown picture is held whole, unless it is all there is.
        let entry = &mut self.entries[self.selected];
        if entry.source.is_some() || entry.reload.is_some() {
            entry.set_full(None);
        }
        self.reading = None;
        self.serial = 0;
        self.selected = if forward {
            (self.selected + 1) % self.entries.len()
        } else {
            (self.selected + self.entries.len() - 1) % self.entries.len()
        };
        self.reset_view();
        let entry = &mut self.entries[self.selected];
        // A picture that could not be read is tried again on return.
        entry.error = None;
        // One the transcript is drawing shows at once, and its pixels are
        // shared rather than held twice.
        if let (Some(answer), Some(source)) = (&self.answer, &entry.reload)
            && let Some(handle) = answer.drawn(source)
        {
            entry.set_full(Some(handle));
        }
        self.read(host)
    }
    fn reset_view(&mut self) {
        self.geometry.tiled_offset.set(iced::Vector::default());
        self.set_view(Default::default());
    }
    /// Draws the picture with `state`'s zoom and pan from the next frame.
    fn set_view(&mut self, state: iced::widget::image::viewer::State) {
        self.reset = self.reset.wrapping_add(1);
        self.geometry.state.set(state);
    }
    /// Zooms in or out by one step about the viewer's center.
    fn zoom(&mut self, zoom_in: bool) {
        let factor = if zoom_in {
            ZOOM_STEP
        } else {
            ZOOM_STEP.recip()
        };
        let state = self.geometry.state.get();
        // Unmeasured, nothing has panned yet, so recentering loses nothing.
        let (fitted, bounds) = self.geometry.measure.get().unwrap_or_default();
        let next = state.zoomed(factor, MIN_ZOOM, MAX_ZOOM, fitted, bounds);
        let ratio = next.scale() / state.scale().max(f32::EPSILON);
        let offset = self.geometry.tiled_offset.get();
        let axis = |o: f32, f: f32, b: f32| {
            if f * next.scale() > b { o * ratio } else { 0.0 }
        };
        self.geometry.tiled_offset.set(iced::Vector::new(
            axis(offset.x, fitted.width, bounds.width),
            axis(offset.y, fitted.height, bounds.height),
        ));
        self.set_view(next);
    }
    /// The zoom relative to the fitted picture.
    pub(in crate::app) fn zoom_scale(&self) -> f32 {
        self.geometry.state.get().scale()
    }
    /// What the zoom readout says: "Fit" while the picture is fitted, else
    /// how large it is drawn, as the canvas last measured it.
    pub(in crate::app) fn zoom_label(&self) -> String {
        match self.geometry.percent.get() {
            Some(percent) if !self.geometry.fitted() => format!("{percent}%"),
            _ => "Fit".to_owned(),
        }
    }
    /// Zoom out, the zoom readout that fits the picture when pressed, and
    /// zoom in.
    fn zoom_controls(&self, host: ViewerHost) -> Element<'_, Message> {
        let scale = self.zoom_scale();
        let fitted = self.geometry.fitted();
        let percent = self.geometry.percent.get();
        let label = self.zoom_label();
        let description = match percent {
            Some(percent) if fitted => format!("Fitted to the viewer, at {percent}% of its size"),
            Some(percent) => format!("Zoomed to {percent}% of its size"),
            None => "Fitted to the viewer".to_owned(),
        };
        let readout = crate::interaction::tooltip(
            crate::ui_controls::button::quiet(label)
                // Room for a small picture zoomed far in, so the zoom
                // buttons beside it stay under the pointer as it grows.
                .keep_room_for(["Fit", "100%", "10000%"])
                .name("Fit to the viewer")
                .description(description)
                .on_press(action(Action::ImageFit(host))),
            crate::interaction::RichTip::new("Fit to the viewer").shortcut(primary_chord("0")),
        );
        crate::ui_controls::toolbar_actions(vec![
            crate::ui_controls::icon_button(
                Icon::ZoomOut,
                crate::interaction::RichTip::new("Zoom out").shortcut(primary_chord("-")),
            )
            .on_press_maybe((scale > MIN_ZOOM).then(|| action(Action::ImageZoom(host, false))))
            .disabled_reason("Zoomed out as far as it goes")
            .into(),
            readout,
            crate::ui_controls::icon_button(
                Icon::ZoomIn,
                crate::interaction::RichTip::new("Zoom in").shortcut(primary_chord("=")),
            )
            .on_press_maybe((scale < MAX_ZOOM).then(|| action(Action::ImageZoom(host, true))))
            .disabled_reason("Zoomed in as far as it goes")
            .into(),
        ])
    }

    /// Where Open in another app sends the shown image, if anywhere.
    pub(super) fn external(&self) -> Option<External> {
        self.entry_external(&self.entries[self.selected])
    }
    #[cfg(test)]
    pub(in crate::app) fn url(&self) -> Option<Url> {
        match self.external()? {
            External::Url(url) => Some(url),
            External::Device(_) | External::Stored { .. } => None,
        }
    }
    fn entry_external(&self, entry: &Entry) -> Option<External> {
        // Managed snapshot paths are non-authority hints: another app gets
        // a copy of the verified bytes, never the hint. Bytes the viewer
        // couldn't read, another app couldn't be given either.
        if let Some(reference) = &entry.stored {
            if entry.unreadable.is_some() {
                return None;
            }
            return Some(External::Stored {
                reference: reference.clone(),
                remote: self.remote,
            });
        }
        let path = &entry.path;
        let file = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            let url = Url::parse(path).ok()?;
            match url.scheme() {
                "http" | "https" => return Some(External::Url(url)),
                "file" => url.to_file_path().ok()?,
                _ => return None,
            }
        };
        // A device's file is copied here first: this computer's apps can't
        // reach the device.
        Some(if self.remote {
            External::Device(file)
        } else {
            External::Url(Url::from_file_path(&file).ok()?)
        })
    }
    /// The pixels the viewer `host` shows now, which Ctrl+C copies; none
    /// while the picture is still being read.
    pub(in crate::app) fn selected_image(&self, host: ViewerHost) -> Option<ImageRef> {
        self.entries[self.selected]
            .shown()
            .map(|handle| ImageRef::Viewer(host, handle.id()))
    }
    /// The viewer entry drawn with `image`, if it is still the one shown. A
    /// menu left open across navigation must not act on another image; one
    /// opened on the preview acts on the same picture once it is whole.
    pub(in crate::app) fn resolve(
        &self,
        image: iced::advanced::image::Id,
    ) -> Option<clipboard::Resolved> {
        let entry = &self.entries[self.selected];
        let drawn = [&entry.preview, &entry.full]
            .into_iter()
            .flatten()
            .any(|handle| handle.id() == image);
        if !drawn {
            return None;
        }
        Some(clipboard::Resolved {
            item: None,
            handle: entry.shown()?.clone(),
            // Copy reads the whole picture again unless it is shown whole.
            source: entry
                .full
                .is_none()
                .then(|| entry.source.clone().zip(self.origin.clone()))
                .flatten(),
            path: entry.file_path(),
            external: self.entry_external(entry),
        })
    }
    /// The viewer over the transcript of the conversation `target` shows,
    /// in a pane whose trailing `clearance` belongs to a
    /// control floating over its corner, such as the inspector toggle. It
    /// holds the pane's keyboard while it is open (see [`viewer_focus`]);
    /// the composer below it keeps its own. `pane_has_keyboard` is whether
    /// either does, rather than another pane.
    pub(in crate::app) fn pane_view(
        &self,
        target: Target,
        clearance: f32,
        pane_has_keyboard: bool,
    ) -> Element<'_, Message> {
        let trailing = step::GAP_M.max(clearance);
        let [toolbar, label, canvas] = self.parts(ViewerHost::Pane(target));
        // Escape closes the image from the composer too, which keeps the
        // other keys for the draft. The line keeps the room it needs with all
        // of them, so the image doesn't move as the keyboard does.
        let on_viewer = self.keyboard.is_some();
        let hint = crate::ui_controls::reserving(
            self.hint(on_viewer, on_viewer || pane_has_keyboard),
            [self.hint(true, true)],
            iced::alignment::Vertical::Top,
        );
        let ringed = self.keyboard == Some(ViewerFocus::Image { ringed: true });
        let canvas = widget::container(canvas)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(crate::ui_controls::FOCUS_RING_REACH)
            .class(cosmic::theme::Container::custom(move |theme| {
                widget::container::Style {
                    border: iced::Border {
                        color: if ringed {
                            design::accent_color(theme)
                        } else {
                            iced::Color::TRANSPARENT
                        },
                        width: design::BORDER_WIDTH,
                        ..Default::default()
                    },
                    ..Default::default()
                }
            }));
        let viewer = widget::column::with_children(vec![toolbar, label, canvas.into(), hint])
            .spacing(step::GAP_S)
            .padding(iced::Padding::from([step::GAP_S, step::GAP_M]).right(trailing))
            .width(Length::Fill)
            .height(Length::Fill);
        // The pane gives its keyboard to the image while the viewer is open
        // (see `card_keyboard_focus`), so the arrows browse and Escape closes
        // the viewer.
        let image = viewer_focus(target.card);
        let known = self.keyboard;
        let held: Element<'_, Message> =
            holder::image_holder(image.clone(), self.spoken_name(), viewer);
        crate::interaction::focus_reported(held, move |focused| {
            let keyboard = focused.map(|focused| {
                if focused.is(&image) {
                    ViewerFocus::image(known)
                } else {
                    ViewerFocus::Command
                }
            });
            (keyboard != known).then(|| action(Action::ImageKeyboard(target, keyboard)))
        })
    }
    /// The image shown and its place in the gallery, as a screen reader says
    /// it when the keyboard comes to it.
    fn spoken_name(&self) -> String {
        let label = &self.entries[self.selected].label;
        let number = self.selected + 1;
        let place = match self.entries.len() {
            1 => "Image".to_owned(),
            count => format!("Image {number} of {count}"),
        };
        // A picture without a name is called by its number already.
        if *label == format!("Image {number}") {
            place
        } else {
            format!("{place}, {label}")
        }
    }
    /// The viewer as a dialog over the workspace, for an image that no
    /// conversation shows. It answers Escape itself, so nothing focused
    /// beneath it can claim the key first.
    pub(in crate::app) fn dialog_view(&self) -> Element<'_, Message> {
        let host = ViewerHost::Dialog;
        let [toolbar, label, canvas] = self.parts(host);
        let dialog = dialog_ui::overlay(
            dialog_ui::surface(
                widget::column::with_children(vec![toolbar, label, canvas, self.hint(true, true)])
                    .spacing(step::GAP_S)
                    .height(Length::Fill),
                f32::MAX,
            ),
            Some(action(Action::CloseImage(host))),
            1.0,
        );
        // Escape that an open context menu claims closes only the menu.
        crate::interaction::unclaimed_key(dialog, move |event| {
            matches!(
                event,
                iced::keyboard::Event::KeyPressed {
                    key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
                    ..
                }
            )
            .then_some(action(Action::EscapeImageDialog))
        })
    }
    /// The toolbar, the image's label and the canvas, each acting on the
    /// viewer `host` shows. Every command is an icon with a tooltip, so a
    /// narrow pane keeps all of them.
    fn parts(&self, host: ViewerHost) -> [Element<'_, Message>; 3] {
        let entry = &self.entries[self.selected];
        let image = entry
            .shown()
            .map(|handle| ImageRef::Viewer(host, handle.id()));
        // A lone image has nothing to browse to, so it draws no "1 / 1"
        // between two arrows that could never be pressed. The browsing keeps
        // its one slot either way, so a picture joining or leaving the gallery
        // doesn't shift the commands after it and drop their focus.
        let navigation: Element<'_, Message> = if self.entries.len() > 1 {
            widget::row::with_children(vec![
                icon(
                    Icon::ChevronLeft,
                    crate::interaction::RichTip::new("Previous image").shortcut("Left"),
                    true,
                    Action::ImageNext(host, false),
                ),
                design::caption(format!("{} / {}", self.selected + 1, self.entries.len()))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
                icon(
                    Icon::ChevronRight,
                    crate::interaction::RichTip::new("Next image").shortcut("Right"),
                    true,
                    Action::ImageNext(host, true),
                ),
            ])
            .spacing(step::GAP_S)
            .align_y(iced::Alignment::Center)
            .into()
        } else {
            iced::widget::Space::new().into()
        };
        let open_externally: Element<'_, Message> =
            crate::ui_controls::icon_button(Icon::PopOut, "Open in another app")
                .on_press_maybe(self.external().map(|_| action(Action::ImageExternal(host))))
                .disabled_reason(
                    entry
                        .unreadable
                        .as_ref()
                        .map_or(std::borrow::Cow::Borrowed(NO_EXTERNAL_FILE), |unreadable| {
                            unreadable.reason().into()
                        }),
                )
                .into();
        let mut close = crate::ui_controls::icon_button(
            Icon::Close,
            crate::interaction::RichTip::new("Close image").shortcut("Escape"),
        )
        .on_press(action(Action::CloseImage(host)));
        if host == ViewerHost::Dialog {
            close = close.id(dialog_focus());
        }
        let toolbar = vec![
            navigation,
            iced::widget::Space::new().width(Length::Fill).into(),
            crate::ui_controls::toolbar_actions(vec![
                crate::ui_controls::icon_button(
                    Icon::Copy,
                    crate::interaction::RichTip::new("Copy image").shortcut(copy_chord()),
                )
                .on_press_maybe(image.map(|image| action(Action::Image(image, ImageCommand::Copy))))
                .disabled_reason(if entry.error.is_some() {
                    "The image couldn't be read"
                } else {
                    "The image is still loading"
                })
                .into(),
                open_externally,
            ]),
            self.zoom_controls(host),
            close.into(),
        ];
        // Tab reaches each command in turn, and Space presses the focused
        // one as Enter does; the arrows stay the viewer's.
        let toolbar = crate::interaction::space_presses(
            widget::row::with_children(toolbar)
                .spacing(step::GAP_S)
                .align_y(iced::Alignment::Center),
        );
        let canvas: Element<'_, Message> = match (entry.shown(), image) {
            (Some(handle), Some(image)) => {
                let surface: Element<'_, Message> = if let Some(tiled) = &entry.full_tiled {
                    canvas::resettable_tiled(
                        self.reset,
                        self.geometry.clone(),
                        host,
                        tiled.clone(),
                        MIN_ZOOM,
                        MAX_ZOOM,
                    )
                } else {
                    let viewer: Element<'_, Message> =
                        iced::widget::image::Viewer::new(handle.clone())
                            .width(Length::Fill)
                            .height(Length::Fill)
                            .content_fit(canvas::CONTENT_FIT)
                            .min_scale(MIN_ZOOM)
                            .max_scale(MAX_ZOOM)
                            .into();
                    canvas::resettable(
                        self.reset,
                        self.geometry.clone(),
                        host,
                        handle.clone(),
                        viewer,
                    )
                };
                crate::interaction::context_menu(
                    surface,
                    clipboard::menu(
                        image,
                        entry.file_path().is_some(),
                        self.entry_external(entry).is_some(),
                    ),
                )
            }
            _ => widget::container(design::caption(
                entry.error.as_deref().unwrap_or("Loading image…"),
            ))
            .center(Length::Fill)
            .into(),
        };
        let label: Element<'_, Message> = match (&entry.error, &entry.full, &entry.preview) {
            (Some(error), _, Some(_)) => {
                design::caption(format!("{} · {error}", entry.label)).into()
            }
            // The transcript's smaller preview stands in meanwhile.
            (None, None, Some(_)) if entry.source.is_some() => {
                design::caption(format!("{} · Loading full size…", entry.label)).into()
            }
            _ => design::caption(entry.label.as_str()).into(),
        };
        [toolbar, label, canvas]
    }
    /// What the pointer does on the canvas, and the keys that act where the
    /// keyboard is: those on the image, with `on_image`, and Escape, where it
    /// `closes` the viewer.
    fn hint(&self, on_image: bool, closes: bool) -> Element<'_, Message> {
        let copy = copy_chord();
        let copy = [copy.as_str()];
        let browse = ["Left", "Right"];
        let close = ["Escape"];
        let mut hints: Vec<(&[&str], &str)> = Vec::with_capacity(3);
        if on_image {
            if self.entries.len() > 1 {
                hints.push((&browse, "browse"));
            }
            hints.push((&copy, "copy"));
        }
        if closes {
            hints.push((&close, "close"));
        }
        widget::row::with_children(vec![
            design::caption("Scroll to zoom · Drag to pan").into(),
            crate::interaction::key_hints(hints),
        ])
        .spacing(space::M)
        .align_y(iced::Alignment::Start)
        .into()
    }
}

/// The chord that copies the image: the platform's command key with C.
fn copy_chord() -> String {
    primary_chord("C")
}

/// The platform's command key with `key`, as a tooltip shows it.
fn primary_chord(key: &str) -> String {
    format!("{}+{key}", crate::settings::ModifierNames::CURRENT.primary)
}

/// Why Open in another app can't be pressed: the picture came inline, with
/// no file or stored copy, or from a path the viewer can't hand on.
const NO_EXTERNAL_FILE: &str = "This image has no file another app can open";

/// The zoom range, relative to the picture fitted to the viewer.
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 20.0;
/// How far one press of Zoom in or Zoom out goes.
const ZOOM_STEP: f32 = 1.25;

/// Where an open image viewer is drawn, and so which one an action means.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ViewerHost {
    /// Over the transcript of the conversation `Target` shows. The pane's
    /// composer and the rest of the workspace stay usable around it.
    Pane(Target),
    /// A dialog over the workspace, for an image no conversation shows: a
    /// file opened from the device browser, itself a dialog.
    Dialog,
}

impl ViewerHost {
    /// The pane the viewer is open in.
    pub(super) fn card(self) -> Option<CardId> {
        match self {
            Self::Pane(target) => Some(target.card),
            Self::Dialog => None,
        }
    }
}

/// What in a pane's image viewer has the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerFocus {
    /// The image, on which the arrows browse. It is `ringed` where the
    /// pointer didn't put the keyboard there.
    Image { ringed: bool },
    /// One of the toolbar's commands, which leaves the image its keys.
    Command,
}
impl ViewerFocus {
    /// The image as it has the keyboard now, where `known` had it before.
    /// What brought the keyboard decides the ring once, as it arrives; only
    /// a press puts the ring away after that.
    fn image(known: Option<Self>) -> Self {
        let ringed = match known {
            Some(Self::Image { ringed }) => ringed && !crate::interaction::pointer_pressed_last(),
            Some(Self::Command) | None => !crate::interaction::pointer_used_last(),
        };
        Self::Image { ringed }
    }
}

/// Where the keyboard starts in the viewer shown as a dialog.
pub(in crate::app) fn dialog_focus() -> iced::widget::Id {
    iced::widget::Id::new("dialog.image-viewer.close")
}

/// The control that holds a pane's keyboard while its image viewer is open.
pub(in crate::app) fn viewer_focus(card: CardId) -> iced::widget::Id {
    card_control_id(card, "image-viewer")
}

impl Cagents {
    /// The gallery the viewer `host` shows, if it is open.
    pub(in crate::app) fn image_viewer(&self, host: ViewerHost) -> Option<&Gallery> {
        match host {
            ViewerHost::Pane(target) => match self.cards.get(&target.card) {
                Some(CardRuntime::Chat(runtime)) if runtime.target == target => {
                    runtime.image_viewer.as_ref()
                }
                _ => None,
            },
            ViewerHost::Dialog => self.chat_ui.image_dialog.as_ref(),
        }
    }
    /// Every open viewer of the stored image `reference` names offers it to
    /// another app again, or, with why its copy couldn't be read, no longer
    /// does until a read of it finds it.
    fn stored_image_readable(
        &mut self,
        reference: &chat::ImageReference,
        unreadable: Option<&Unreadable>,
    ) {
        let panes = self.cards.values_mut().filter_map(|card| match card {
            CardRuntime::Chat(runtime) => runtime.image_viewer.as_mut(),
            _ => None,
        });
        let parked = self
            .chat_ui
            .parked
            .values_mut()
            .filter_map(|runtime| runtime.image_viewer.as_mut());
        for gallery in panes
            .chain(parked)
            .chain(self.chat_ui.image_dialog.as_mut())
        {
            gallery.readable(reference, unreadable);
        }
        // A preview that couldn't be drawn no longer offers another app a
        // copy that turned out to be unreadable, and says why instead.
        let Some(unreadable) = unreadable else {
            return;
        };
        let runtimes = self
            .cards
            .values_mut()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) => Some(&mut **runtime),
                _ => None,
            })
            .chain(
                self.chat_ui
                    .parked
                    .values_mut()
                    .map(|runtime| &mut **runtime),
            );
        for runtime in runtimes {
            let shown: Vec<String> = runtime
                .active_items()
                .into_iter()
                .flatten()
                .filter(|item| {
                    matches!(&item.content, ItemContent::Image {
                        reference: Some(stored), ..
                    } if stored.sha256 == reference.sha256)
                })
                .map(|item| runtime.cache_key(item).to_owned())
                .collect();
            for key in shown {
                if let Some(cached) = runtime.presentation_cache_mut().get_mut(&key)
                    && cached.image_unavailable
                    && !cached.image_unreadable
                {
                    cached.image_unreadable = true;
                    cached.image_passing = unreadable.passing();
                    cached.image_error = Some(unreadable.preview());
                }
            }
        }
    }
    fn image_viewer_mut(&mut self, host: ViewerHost) -> Option<&mut Gallery> {
        match host {
            ViewerHost::Pane(target) => self.chat_runtime_mut(target)?.image_viewer.as_mut(),
            ViewerHost::Dialog => self.chat_ui.image_dialog.as_mut(),
        }
    }
    /// Makes room for the picture the viewer `host` shows, if its read lacks
    /// memory, and says whether it still does. The reader asked for the whole
    /// picture, so, like a preview they asked for, it outranks the previews
    /// transcripts read on their own: theirs go, those out of sight first and
    /// the pane's own last, until it fits.
    fn make_viewer_room(&mut self, host: ViewerHost) -> bool {
        let Some(pressure) = self.image_viewer(host).and_then(Gallery::lacking) else {
            return false;
        };
        let own = match host {
            ViewerHost::Pane(target) => Some(target),
            ViewerHost::Dialog => None,
        };
        let missing = self.release_unseen_figures(pressure.missing(), own);
        let mut panes: Vec<_> = self
            .cards
            .values_mut()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) => Some(&mut **runtime),
                _ => None,
            })
            .collect();
        panes.sort_by_key(|runtime| Some(runtime.target) == own);
        let missing = make_room(panes, missing);
        if missing == 0
            && let Some(reading) = self
                .image_viewer_mut(host)
                .and_then(|gallery| gallery.reading.as_mut())
        {
            reading.lacking = None;
        }
        missing > 0
    }
    /// Answers a viewer control or key: `None` for an action that isn't one.
    pub(super) fn image_viewer_action(&mut self, action: &Action) -> Option<Task<Message>> {
        match *action {
            Action::OpenImage(target, ref row) => {
                let runtime = self.chat_runtime_mut(target)?;
                let item = runtime.action_item(row)?;
                let Some(mut gallery) = Gallery::new(runtime, runtime.cache_key(item)) else {
                    return Some(Task::none());
                };
                let read = gallery.read(ViewerHost::Pane(target));
                let opener = crate::interaction::key_pressed_control();
                Some(Task::batch([
                    read,
                    self.open_image_viewer(target, gallery, opener),
                ]))
            }
            Action::ResumeImageViewer(target, serial) => {
                let runtime = self.chat_card_runtime_mut(target)?;
                let mut gallery = runtime.image_viewer.take()?;
                let read = if gallery.resume(serial, runtime.is_visible()) {
                    gallery.refresh(runtime);
                    gallery.read(ViewerHost::Pane(target))
                } else {
                    Task::none()
                };
                runtime.image_viewer = Some(gallery);
                Some(read)
            }
            Action::FocusImage(target) => Some(self.focus_image_viewer(target)),
            Action::ImageKeyboard(target, keyboard) => {
                self.image_viewer_mut(ViewerHost::Pane(target))?.keyboard = keyboard;
                Some(Task::none())
            }
            Action::CloseImage(host) => {
                match host {
                    ViewerHost::Pane(target) => {
                        let runtime = self.chat_runtime_mut(target)?;
                        // Closed from the composer, it leaves the keyboard
                        // there, and closed with the pointer there is no
                        // place on the keyboard to go back to.
                        let opener = runtime
                            .image_viewer
                            .as_ref()
                            .filter(|gallery| gallery.keyboard.is_some())
                            .and_then(|gallery| gallery.opener.clone())
                            .filter(|_| !crate::interaction::pointer_pressed_last());
                        runtime.dismiss_image_viewer();
                        // Its controls go with it, so the keyboard returns
                        // to what a key opened it from, or to the pane's own
                        // control: the composer, usually.
                        if self.card_holds_keyboard(target.card) {
                            // The key that closed it, pressed twice, is no
                            // message to send from the composer below.
                            self.rest_pane_keys(target.card);
                            let pane = self.card_keyboard_focus(target.card);
                            let focus = match opener {
                                // It may have been scrolled out of view
                                // while the image covered it.
                                Some(opener) => crate::workspace_widget::focus_or(opener, pane)
                                    .chain(crate::interaction::reveal_focused()),
                                None => iced::widget::operation::focus(pane),
                            };
                            return Some(focus.map(cosmic::Action::App));
                        }
                    }
                    ViewerHost::Dialog => return Some(self.close_device_image()),
                }
                Some(Task::none())
            }
            Action::EscapeImageDialog => {
                self.input_focus.escape_answered = true;
                Some(self.close_device_image())
            }
            Action::ImageNext(host, forward) => {
                let read = self
                    .image_viewer_mut(host)
                    .map_or_else(Task::none, |gallery| gallery.next(host, forward));
                // The image it moves off keeps its own pixels only while
                // shown: one the transcript has let go leaves the viewer now.
                if let ViewerHost::Pane(target) = host
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    sync_viewer(runtime);
                }
                // One the transcript still holds is out of sight now, so its
                // memory can go to a picture that waits.
                self.make_image_room();
                Some(read)
            }
            Action::ViewerLoaded(
                host,
                serial,
                ref id,
                Viewed::Loaded(Loaded::Deferred(ref pressure)),
            ) if self
                .image_viewer(host)
                .is_some_and(|gallery| gallery.awaits(serial, id) && !gallery.gave_up()) =>
            {
                let read = self
                    .image_viewer_mut(host)
                    .map_or_else(Task::none, |gallery| {
                        gallery.read_whole(host, Some(pressure.clone()))
                    });
                self.make_image_room();
                Some(read)
            }
            Action::ViewerLoaded(host, serial, ref id, ref loaded) => {
                if let Some(gallery) = self.image_viewer_mut(host) {
                    gallery.loaded(serial, id, loaded.clone());
                }
                Some(Task::none())
            }
            Action::ImageFit(host) => {
                if let Some(gallery) = self.image_viewer_mut(host) {
                    gallery.reset_view();
                }
                Some(Task::none())
            }
            Action::ImageZoom(host, zoom_in) => {
                if let Some(gallery) = self.image_viewer_mut(host) {
                    gallery.zoom(zoom_in);
                }
                Some(Task::none())
            }
            Action::ImageZoomed(host, percent) => {
                if let Some(gallery) = self.image_viewer(host) {
                    gallery.geometry.percent.set(percent);
                }
                Some(Task::none())
            }
            // The file opens elsewhere whether or not its pixels decoded
            // here: one too large to show is exactly the one to open
            // externally.
            Action::ImageExternal(host) => {
                Some(match self.image_viewer(host).and_then(Gallery::external) {
                    Some(external) => self.open_image_externally(external, host.card()),
                    None => Task::none(),
                })
            }
            _ => None,
        }
    }
    /// Opens `gallery` over the transcript of the conversation `target`, as
    /// [`Runtime::show_image`] does. The pictures it covers leave sight, and
    /// their memory goes to any picture that waits for it.
    pub(super) fn open_image_viewer(
        &mut self,
        target: Target,
        gallery: Gallery,
        opener: Option<iced::widget::Id>,
    ) -> Task<Message> {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.show_image(gallery, opener);
        }
        self.make_image_room();
        // The keyboard moves to the viewer, as a press on the image would
        // leave it, unless the pane doesn't hold it.
        self.focus_image_viewer(target)
    }
    pub(super) fn focus_image_viewer(&self, target: Target) -> Task<Message> {
        if !self.card_holds_keyboard(target.card) {
            return Task::none();
        }
        iced::widget::operation::focus(viewer_focus(target.card)).map(cosmic::Action::App)
    }
    /// A key for the focused pane's image viewer, which holds that pane's
    /// keyboard rather than the whole window's. A key a control took, such
    /// as an arrow or Ctrl+C in the composer, is that control's; so is
    /// Escape there, which closes the viewer itself.
    pub(in crate::app) fn pane_image_key(
        &mut self,
        event: &iced::keyboard::Event,
        captured: bool,
    ) -> Option<(Task<Message>, Projection)> {
        if captured {
            return None;
        }
        let card = self.composing_card()?;
        if !self.card_holds_keyboard(card) {
            return None;
        }
        let runtime = match self.cards.get(&card)? {
            CardRuntime::Chat(runtime) => runtime,
            // A file pane showing an image copies it, every pixel, with the
            // chord a viewer does.
            CardRuntime::Repository(runtime) if runtime.shown_image().is_some() => {
                return self.pane_file_image_key(card, event);
            }
            CardRuntime::PullRequests(pane) if pane.runtime.shown_image().is_some() => {
                return self.pane_file_image_key(card, event);
            }
            _ => return None,
        };
        runtime.image_viewer.as_ref()?;
        self.image_key(ViewerHost::Pane(runtime.target), event)
    }
    /// Ctrl+C over the image file pane `card` shows; other keys are the
    /// pane's.
    fn pane_file_image_key(
        &mut self,
        card: CardId,
        event: &iced::keyboard::Event,
    ) -> Option<(Task<Message>, Projection)> {
        let repeat = cagents_ui_kit::image_clipboard::copy_press(event)?;
        Some(if repeat {
            (Task::none(), Projection::Unchanged)
        } else {
            (self.copy_pane_image(card), Projection::Full)
        })
    }
    /// What `event` does in the open viewer `host`: Left and Right browse,
    /// Ctrl+C copies the image shown, Ctrl+=, Ctrl+- and Ctrl+0 zoom in, out
    /// and to fit, and Escape closes a pane's viewer. The
    /// dialog answers its own Escape (see [`Gallery::dialog_view`]).
    pub(in crate::app) fn image_key(
        &mut self,
        host: ViewerHost,
        event: &iced::keyboard::Event,
    ) -> Option<(Task<Message>, Projection)> {
        use iced::keyboard::{Key, key::Named};
        let iced::keyboard::Event::KeyPressed {
            key,
            physical_key,
            modifiers,
            ..
        } = event
        else {
            return None;
        };
        let image = self.image_viewer(host)?.selected_image(host);
        // The chords that size an editor's or a terminal's text zoom the
        // picture, fitting it again for 0. Plain keys stay the draft's.
        if let Some(delta) = crate::interaction::font_zoom_chord(key, *physical_key, *modifiers) {
            let zoom = match delta {
                0 => Action::ImageFit(host),
                delta => Action::ImageZoom(host, delta > 0),
            };
            let task = self.image_viewer_action(&zoom).unwrap_or_else(Task::none);
            // The toolbar shows the new zoom.
            return Some((task, Projection::Full));
        }
        if let Some(repeat) = cagents_ui_kit::image_clipboard::copy_press(event) {
            // A held chord copies once, and nothing is copied while the
            // picture is still being read.
            return Some(match image {
                Some(image) if !repeat => (
                    self.image_command(image, ImageCommand::Copy),
                    Projection::Full,
                ),
                _ => (Task::none(), Projection::Unchanged),
            });
        }
        let plain = modifiers.is_empty();
        match key {
            Key::Named(Named::Escape) if plain && matches!(host, ViewerHost::Pane(_)) => Some((
                self.image_viewer_action(&Action::CloseImage(host))
                    .unwrap_or_else(Task::none),
                Projection::Full,
            )),
            Key::Named(direction @ (Named::ArrowLeft | Named::ArrowRight)) if plain => {
                let read = self
                    .image_viewer_action(&Action::ImageNext(host, *direction == Named::ArrowRight))
                    .unwrap_or_else(Task::none);
                // Stepping through the gallery changes only the viewer.
                Some((read, Projection::Unchanged))
            }
            _ => None,
        }
    }
}

/// Whether the picture `item` shows, whose preview couldn't be drawn, can
/// be opened in another app: the app stores it, and its stored copy was
/// read, so only drawing it here failed. A read that never finished says
/// nothing of the copy and leaves no error.
pub(super) fn openable(item: &chat::Item, cached: &CachedItem) -> bool {
    cached.image_unavailable
        && !cached.image_unreadable
        && cached.image_error.is_some()
        && matches!(
            item.content,
            ItemContent::Image {
                reference: Some(_),
                ..
            }
        )
}

impl Runtime {
    pub(super) fn image_preview(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
    ) -> Element<'static, Message> {
        let label = match &item.content {
            ItemContent::Image { description, .. } if !description.is_empty() => {
                description.clone()
            }
            content => tiles::file_name(content).unwrap_or("Image").to_owned(),
        };
        let Some(handle) = &cached.image else {
            // A preview whose pixels are being read again keeps its room, and
            // says so inside it, so returning to the conversation doesn't
            // shift it as they arrive.
            let room = |note: &str| -> Element<'static, Message> {
                let caption = design::caption(format!("{label} · {note}"));
                match cached.image_size {
                    Some((width, height)) => widget::container(iced::widget::stack![
                        preview::room(width, height),
                        widget::container(caption).center(Length::Fill),
                    ])
                    // Where the loaded picture's highlight ring is.
                    .padding(tiles::INSET)
                    .into(),
                    None => caption.into(),
                }
            };
            return if cached.image_unavailable {
                let caption = design::caption(
                    cached
                        .image_error
                        .clone()
                        .unwrap_or_else(|| format!("{label} · Preview unavailable")),
                );
                let row = self.row_target(item);
                let (offer, press) = if openable(item, cached) {
                    // Its stored copy was read; only drawing it here failed,
                    // so another app may still show it.
                    (
                        "Open in another app",
                        Action::OpenImageExternally(self.target, row),
                    )
                } else if cached.image_passing {
                    ("Try again", Action::LoadImage(self.target, row))
                } else {
                    return caption.into();
                };
                widget::column::with_children(vec![
                    caption.into(),
                    crate::ui_controls::owned(
                        self.row_target(item),
                        crate::ui_controls::button::secondary(offer).on_press(action(press)),
                    ),
                ])
                .spacing(step::GAP_XS)
                .into()
            } else if cached.image_wait.is_some() {
                room("Waiting for preview memory…")
            } else if cached.image_source.is_some()
                && interest(self)
                    .iter()
                    .any(|candidate| std::ptr::eq(candidate.as_ref(), item))
            {
                room("Loading preview…")
            } else {
                widget::column::with_children(vec![
                    design::caption(label).into(),
                    crate::ui_controls::owned(
                        self.row_target(item),
                        crate::ui_controls::button::secondary("Load preview").on_press(action(
                            Action::LoadImage(self.target, self.row_target(item)),
                        )),
                    ),
                ])
                .spacing(step::GAP_XS)
                .into()
            };
        };
        let preview = preview::image(handle.clone());
        let image = ImageRef::Transcript(self.target, handle.id());
        let path = clipboard::has_copyable_path(self, &item.content);
        // The picture is the control that opens it: it highlights under the
        // pointer and when focused, and says what it is when lingered on.
        let button = crate::interaction::a11y_target(
            widget::button::custom(preview)
                .name(label.clone())
                .class(crate::ui_controls::control_style(false, None))
                .padding(tiles::INSET)
                .on_press(action(Action::OpenImage(
                    self.target,
                    self.row_target(item),
                ))),
        );
        crate::ui_controls::owned(
            self.row_target(item),
            crate::interaction::context_menu_lazy(
                crate::interaction::tooltip(button, label),
                move || clipboard::menu(image, path, false),
            ),
        )
    }
}

/// What the transcript's read of `item` for attempt `attempt` answers in
/// `runtime`, whose pane is `elsewhere` or not.
#[cfg(test)]
pub(super) fn answer_for_test(
    runtime: &Runtime,
    item: Arc<chat::Item>,
    attempt: u64,
    elsewhere: Option<&str>,
) -> Option<Message> {
    use iced::futures::StreamExt;
    let source = Source {
        target: runtime.target,
        origin: Origin::of(runtime),
        item,
        fit: Fit::Alone,
        attempt,
        wait: None,
        elsewhere: elsewhere.map(str::to_owned),
    };
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(stream(&source).next())
}

/// What reading the stored copy `reference` names finds when it is gone.
#[cfg(test)]
pub(super) fn missing_for_test(reference: &chat::ImageReference) -> Viewed {
    Viewed::Unreadable(Unreadable {
        label: reference.label(),
        cause: Cause::Store(ReadErrorKind::Missing, None),
        detail: String::new(),
    })
}

#[cfg(test)]
pub(super) fn deferred_for_test() -> Loaded {
    Loaded::Deferred(Pressure::on_pixels(1))
}

#[cfg(test)]
mod tests;
