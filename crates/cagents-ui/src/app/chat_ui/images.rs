//! Image handles are shared with the transcript's cache. Opening the gallery
//! does not decode base64, read a file, or copy a pixel buffer.
use super::*;
mod canvas;
pub(super) mod clipboard;
mod decode;
pub(super) mod figure;
pub(super) mod preview;
pub(super) mod tiles;
pub(in crate::app) use clipboard::{ImageCommand, ImageRef};

// Keep the pixel lease in the decoded buffer itself: cached turns, galleries,
// detached widget trees and renderer host buffers all clone it. Counting cache
// entries alone would release their budget while those clones still exist.
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const ENCODED_BUDGET: usize = 64 * 1024 * 1024;
// Retained RGBA buffers share this budget, including renderer host clones. GPU
// atlas allocations follow iced's separate lifecycle. Decoder-internal scratch
// obeys its best-effort limit; this does not cap total process/renderer memory.
const PIXEL_BUDGET: usize = 128 * 1024 * 1024;
const DECODE_BUDGET: usize = 512 * 1024 * 1024;
const MAX_DECODE_BYTES: u64 = MAX_PIXELS * 16;
// Tiles are decoded small, so a turn's gallery stays loaded as a whole.
pub(super) const RECENT_IMAGES: usize = 16;

pub(super) struct Budget {
    encoded: Arc<tokio::sync::Semaphore>,
    pixels: Arc<tokio::sync::Semaphore>,
    decode: Arc<tokio::sync::Semaphore>,
}
impl Budget {
    pub(super) fn new(encoded: usize, pixels: usize) -> Self {
        Self {
            encoded: Arc::new(tokio::sync::Semaphore::new(encoded)),
            pixels: Arc::new(tokio::sync::Semaphore::new(pixels)),
            decode: Arc::new(tokio::sync::Semaphore::new(DECODE_BUDGET)),
        }
    }
    #[cfg(test)]
    pub(super) fn block_decoder(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.decode
            .clone()
            .try_acquire_many_owned(DECODE_BUDGET as u32)
            .unwrap()
    }
}
fn budget() -> &'static Budget {
    static BUDGET: std::sync::OnceLock<Budget> = std::sync::OnceLock::new();
    BUDGET.get_or_init(|| Budget::new(ENCODED_BUDGET, PIXEL_BUDGET))
}
struct Pixels {
    bytes: Box<[u8]>,
    _pixels: tokio::sync::OwnedSemaphorePermit,
}
/// The exact resource that prevented admission. Waiting does not occupy an
/// image worker, and only real permit release (including last widget/gallery
/// owners) can satisfy it. Semaphore admission remains the memory authority.
#[derive(Clone)]
pub struct Pressure {
    resource: Arc<tokio::sync::Semaphore>,
    permits: u32,
    retained: bool,
}
impl Pressure {
    /// How much more of the budget the deferred read needs than is free now.
    fn missing(&self) -> usize {
        (self.permits as usize).saturating_sub(self.resource.available_permits())
    }
    pub(super) async fn available(&self) {
        let permit = self.resource.clone().acquire_many_owned(self.permits).await;
        drop(permit);
    }
}
impl PartialEq for Pressure {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.resource, &other.resource)
            && self.permits == other.permits
            && self.retained == other.retained
    }
}
impl Eq for Pressure {}
impl std::hash::Hash for Pressure {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.resource).hash(state);
        self.permits.hash(state);
        self.retained.hash(state);
    }
}
#[cfg(test)]
impl Pressure {
    pub(super) fn for_test(resource: Arc<tokio::sync::Semaphore>, permits: u32) -> Self {
        Self {
            resource,
            permits,
            retained: false,
        }
    }

    /// A read deferred for `permits` bytes of pixels, none of them free.
    pub(in crate::app) fn on_pixels(permits: u32) -> Self {
        Self {
            resource: Arc::new(tokio::sync::Semaphore::new(0)),
            permits,
            retained: true,
        }
    }
}
fn reserve(
    resource: &Arc<tokio::sync::Semaphore>,
    permits: u32,
    retained: bool,
) -> Result<tokio::sync::OwnedSemaphorePermit, Loaded> {
    resource
        .clone()
        .try_acquire_many_owned(permits)
        .map_err(|_| {
            Loaded::Deferred(Pressure {
                resource: resource.clone(),
                permits,
                retained,
            })
        })
}
impl AsRef<[u8]> for Pixels {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}
#[derive(Clone)]
pub enum Loaded {
    Ready(iced::widget::image::Handle),
    Unavailable,
    Failed(String),
    Deferred(Pressure),
}
pub(super) fn bounded_handle(bytes: Vec<u8>, budget: &Budget) -> Loaded {
    bounded_handle_size(bytes, budget, None)
}
fn bounded_handle_size(bytes: Vec<u8>, budget: &Budget, edge: Option<u32>) -> Loaded {
    bounded_handle_within(bytes, budget, edge.map(|edge| (edge, edge)))
}
fn bounded_handle_within(bytes: Vec<u8>, budget: &Budget, bound: Option<(u32, u32)>) -> Loaded {
    decode_handle(
        &bytes,
        budget,
        bound,
        chat::MAX_INLINE_IMAGE_BYTES,
        DecodeAdmission::Defer,
    )
}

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

#[derive(Clone, Copy)]
enum DecodeAdmission {
    Defer,
    Wait,
}
impl DecodeAdmission {
    /// All blocking callers already own an image worker. Acquire transient
    /// memory inside the worker for encoding too, so no job can hold one
    /// resource while waiting on a worker that needs it.
    fn reserve(
        self,
        resource: &Arc<tokio::sync::Semaphore>,
        bytes: u32,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, Loaded> {
        match self {
            Self::Defer => reserve(resource, bytes, false),
            Self::Wait => {
                iced::futures::executor::block_on(resource.clone().acquire_many_owned(bytes))
                    .map_err(|_| Loaded::Unavailable)
            }
        }
    }
}

fn decode_handle(
    bytes: &[u8],
    budget: &Budget,
    bound: Option<(u32, u32)>,
    max_bytes: usize,
    admission: DecodeAdmission,
) -> Loaded {
    if bytes.len() > max_bytes {
        return Loaded::Unavailable;
    }
    let _encoded = match admission.reserve(&budget.encoded, bytes.len() as u32) {
        Ok(permit) => permit,
        Err(loaded) => return loaded,
    };
    // A codec may allocate before revealing its dimensions. Admit its full
    // working set up front so two decoders cannot both hold metadata while
    // waiting to reserve more memory. Previews retry outside the worker.
    let _decode = match admission.reserve(&budget.decode, DECODE_BUDGET as u32) {
        Ok(permit) => permit,
        Err(loaded) => return loaded,
    };
    use image::ImageDecoder;
    let Some((mut decoder, orientation)) = decode::decoder(bytes) else {
        return Loaded::Unavailable;
    };
    let (width, height) = decoder.dimensions();
    let pixel_count = u64::from(width) * u64::from(height);
    if !decode::fits(width, height) || decoder.total_bytes() > MAX_DECODE_BYTES {
        return Loaded::Unavailable;
    }
    // Codec work and decoded pixels fit in the transient reservation. The
    // decoder is gone before conversion, rotation and thumbnailing, which
    // can each use up to one more full-size RGBA buffer.
    let retained_pixels = bound.map_or(pixel_count, |(bound_width, bound_height)| {
        pixel_count.min(u64::from(bound_width) * u64::from(bound_height))
    });
    let mut pixels = match reserve(&budget.pixels, (retained_pixels * 4) as u32, true) {
        Ok(permit) => permit,
        Err(deferred) => return deferred,
    };
    let orientation = orientation.unwrap_or_else(|| {
        decoder
            .orientation()
            .unwrap_or(image::metadata::Orientation::NoTransforms)
    });
    let Ok(decoded) = image::DynamicImage::from_decoder(decoder) else {
        return Loaded::Unavailable;
    };
    // Convert before rotating so orientation scratch always uses RGBA8, even
    // for high-depth input. Both operations remain in the bounded worker.
    let mut decoded = image::DynamicImage::ImageRgba8(decoded.into_rgba8());
    decoded.apply_orientation(orientation);
    let rgba = if let Some((bound_width, bound_height)) = bound
        && (decoded.width() > bound_width || decoded.height() > bound_height)
    {
        decoded.thumbnail(bound_width, bound_height).into_rgba8()
    } else {
        decoded.into_rgba8()
    };
    let (width, height) = rgba.dimensions();
    let Some(excess) = pixels.num_permits().checked_sub(rgba.len()) else {
        return Loaded::Unavailable;
    };
    // Renderer clones retain exactly the actual thumbnail allocation, rather
    // than its conservative square admission reservation.
    drop(pixels.split(excess));
    let bytes = iced::advanced::graphics::core::Bytes::from_owner(Pixels {
        bytes: rgba.into_raw().into_boxed_slice(),
        _pixels: pixels,
    });
    Loaded::Ready(iced::widget::image::Handle::from_rgba(width, height, bytes))
}
fn read_file(path: impl AsRef<Path>) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    // A provider can supply arbitrary paths, including FIFOs. Nonblocking open
    // followed by descriptor metadata rejects special files without waiting.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > chat::MAX_INLINE_IMAGE_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(chat::MAX_INLINE_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= chat::MAX_INLINE_IMAGE_BYTES).then_some(bytes)
}

pub(super) async fn open_external(url: Url) -> Result<(), String> {
    open_external_with(url, crate::file_manager::open_system_url).await
}

async fn open_external_with<F, Fut>(url: Url, opener: F) -> Result<(), String>
where
    F: FnOnce(Url) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    if url.scheme() == "file" {
        let path = url
            .to_file_path()
            .map_err(|_| "The image link does not name a local file".to_owned())?;
        tokio::task::spawn_blocking(move || {
            use std::os::unix::fs::OpenOptionsExt;
            let checked = || -> std::io::Result<()> {
                let file = std::fs::OpenOptions::new().read(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC).open(&path)?;
                let metadata = file.metadata()?;
                if !metadata.is_file() {
                    return Err(std::io::Error::other("the image is not a regular file"));
                }
                if metadata.len() > chat::MAX_INLINE_IMAGE_BYTES as u64 {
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
fn load(item: &chat::Item, origin: &Origin, fit: Fit, admission: DecodeAdmission) -> Loaded {
    load_fit_with_request(item, origin, fit, admission, crate::device_service::request)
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
    load_fit_with_request(item, origin, Fit::Full, DecodeAdmission::Wait, request)
}
fn load_fit_with_request(
    item: &chat::Item,
    origin: &Origin,
    fit: Fit,
    admission: DecodeAdmission,
    request: impl FnOnce(
        crate::device_service::Operation,
    ) -> Result<crate::device_service::Reply, String>,
) -> Loaded {
    let ItemContent::Image {
        path, reference, ..
    } = &item.content
    else {
        return Loaded::Unavailable;
    };
    if let Some(reference) = reference {
        return managed_with_request(
            reference,
            origin.device.is_some(),
            fit.bound(),
            admission,
            request,
        );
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
        return bytes.map_or(Loaded::Unavailable, |bytes| {
            decode_handle(
                &bytes,
                budget(),
                fit.bound(),
                chat::MAX_INLINE_IMAGE_BYTES,
                admission,
            )
        });
    }
    load_file_with_request(Path::new(path), origin, fit, admission, request)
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
            "Cannot preview {path:?}: the child conversation's working directory is unavailable. Ask for a concrete absolute image path."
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
    request: impl FnOnce(
        crate::device_service::Operation,
    ) -> Result<crate::device_service::Reply, String>,
) -> Loaded {
    if let Err(error) = reference.validate() {
        return Loaded::Failed(error);
    }
    let bytes = if remote {
        request(crate::device_service::Operation::ReadImageAsset { reference: reference.clone() })
            .and_then(|reply| match reply {
                crate::device_service::Reply::Image(bytes) if bytes.len() <= crate::device_service::MAX_DEVICE_IMAGE_BYTES => Ok(bytes),
                _ => Err("The selected device did not return a supported image preview. If it runs another cagents version, update it from the device banner or with `cagents device update`.".into()),
            })
    } else {
        chat::attachment_assets::read(reference, crate::device_service::MAX_DEVICE_IMAGE_BYTES)
    };
    match bytes {
        Ok(bytes) => match decode_handle(
            &bytes,
            budget(),
            bound,
            chat::MAX_INLINE_IMAGE_BYTES,
            admission,
        ) {
            Loaded::Unavailable => Loaded::Failed(format!(
                "Cannot preview {}: unsupported, damaged, or larger than the 16 MiB preview limit.",
                reference.label()
            )),
            loaded => loaded,
        },
        Err(error) => Loaded::Failed(format!(
            "Cannot preview {} on its originating device: {error}",
            reference.label()
        )),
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
            crate::device_service::request,
        );
    }
    if crate::device::is_remote() {
        return Loaded::Failed(
            "This image is on another computer, so it can't be shown here.".into(),
        );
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
pub(super) fn managed_thumbnail(reference: &chat::ImageReference) -> Loaded {
    managed_with_request(
        reference,
        crate::device::is_remote(),
        Some((128, 128)),
        DecodeAdmission::Defer,
        crate::device_service::request,
    )
}

#[cfg(test)]
fn bytes_handle(bytes: Vec<u8>) -> Option<iced::widget::image::Handle> {
    match bounded_handle(bytes, &Budget::new(ENCODED_BUDGET, PIXEL_BUDGET)) {
        Loaded::Ready(handle) => Some(handle),
        _ => None,
    }
}

#[derive(Clone)]
pub(super) struct Source {
    target: Target,
    origin: Origin,
    item: Arc<chat::Item>,
    fit: Fit,
    attempt: u64,
    wait: Option<Pressure>,
}
impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target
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
    }
}
fn stream(source: &Source) -> Pin<Box<dyn iced::futures::Stream<Item = Message> + Send>> {
    let source = source.clone();
    Box::pin(iced::futures::stream::once(async move {
        if let Some(pressure) = source.wait {
            pressure.available().await;
        }
        let item = source.item.clone();
        let loaded =
            worker(move || load(&item, &source.origin, source.fit, DecodeAdmission::Defer)).await;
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

/// Staging pasted/selected images shares both worker and memory admission
/// with previews; cancelling the UI task cannot release running blocking work.
pub(super) async fn run_worker<T: Send + 'static>(
    load: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    static WORKERS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    run_admitted(&WORKERS, load).await
}

/// Staging an image: in a device window that includes sending it, which
/// can take minutes on a slow link, so those transfers take turns among
/// themselves rather than holding the slots previews and thumbnails share.
/// Decoding keeps its memory admission either way.
pub(super) async fn run_staging<T: Send + 'static>(
    load: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    static TRANSFERS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    if crate::device::is_remote() {
        run_admitted(&TRANSFERS, load).await
    } else {
        run_worker(load).await
    }
}

async fn run_admitted<T: Send + 'static>(
    workers: &std::sync::OnceLock<Arc<tokio::sync::Semaphore>>,
    load: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let workers = workers.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)));
    let permit = workers
        .clone()
        .acquire_owned()
        .await
        .expect("image workers remain open");
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        load()
    })
    .await
    .map_err(|error| format!("Image processing failed: {error}"))
}

/// Fully decode before publishing durable bytes, with the existing global
/// admission limits. Only a 1-pixel temporary preview is retained and dropped.
pub(super) fn validate_attachment(
    bytes: &[u8],
    max_bytes: u64,
) -> Result<image::ImageFormat, String> {
    if bytes.is_empty()
        || bytes.len() as u64 > max_bytes.min(chat::attachment_assets::MAX_IMAGE_BYTES)
    {
        return Err("Image exceeds this provider's image size limit.".into());
    }
    let format = image::guess_format(bytes).map_err(|_| "The file is not a supported image.")?;
    if !matches!(
        format,
        image::ImageFormat::Png
            | image::ImageFormat::Jpeg
            | image::ImageFormat::Gif
            | image::ImageFormat::WebP
    ) {
        return Err("The file is not a supported attachment image.".into());
    }
    match decode_handle(
        bytes,
        budget(),
        Some((1, 1)),
        chat::attachment_assets::MAX_IMAGE_BYTES as usize,
        DecodeAdmission::Wait,
    ) {
        Loaded::Ready(_) => Ok(format),
        Loaded::Deferred(_) => Err("Image memory is busy. Try attaching the image again.".into()),
        Loaded::Unavailable | Loaded::Failed(_) => {
            Err("The image is damaged or exceeds the image dimensions limit.".into())
        }
    }
}

pub(super) fn thumbnail(path: &Path) -> Loaded {
    thumbnail_with_budget(path, budget())
}

fn thumbnail_with_budget(path: &Path, budget: &Budget) -> Loaded {
    read_file(path).map_or(Loaded::Unavailable, |bytes| {
        bounded_handle_size(bytes, budget, Some(128))
    })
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
    items(runtime).iter().find(|item| {
        matches!(item.content, ItemContent::Image { .. }) && runtime.cache_key(item) == key
    })
}

fn recent(runtime: &Runtime) -> Vec<&Arc<chat::Item>> {
    items(runtime)
        .iter()
        .rev()
        .filter(|item| matches!(item.content, ItemContent::Image { .. }))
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
    /// Opens `gallery` in this pane's viewer. It is what the reader asked
    /// for last, so a draft image still loading from an earlier press on
    /// its tile stays closed when it arrives.
    pub(super) fn show_image(&mut self, mut gallery: Gallery) {
        self.opening_attachment = None;
        if !self.is_visible() {
            gallery.suspend();
        }
        self.image_viewer = Some(gallery);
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
pub(super) fn sync(runtime: &mut Runtime) {
    figure::sync(runtime);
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
    for (active, id, cached) in runtime
        .cache
        .iter_mut()
        .map(|(id, cached)| (parent, id, cached))
        .chain(
            runtime
                .child_cache
                .iter_mut()
                .map(|(id, cached)| (!parent, id, cached)),
        )
    {
        if cached.image_item.is_none() && cached.image_source.is_none() && cached.image.is_none() {
            continue;
        }
        let Some(&fit) = fits.get(id).filter(|_| active) else {
            retire(cached, false);
            continue;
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
                continue;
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
        cached.image_error = None;
    }
    sync(runtime);
}
fn pixel_bytes(cached: &CachedItem) -> usize {
    match cached.image.as_ref() {
        Some(iced::widget::image::Handle::Rgba { pixels, .. }) => pixels.as_ref().len(),
        _ => 0,
    }
}
/// Retire the oldest application owners only until the requested admission
/// can fit. Retained trees may still hold those bytes; the waiter observes the
/// actual semaphore rather than treating this estimate as released capacity.
pub(super) fn evict_ready(runtime: &mut Runtime, mut missing: usize) -> usize {
    let order: Vec<_> = interest(runtime)
        .into_iter()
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
    loaded: Loaded,
) -> Option<usize> {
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
        if pressure.retained {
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
        if !pressure.retained || explicit || evicted || cached.image_wait.is_some() {
            cached.image_wait = Some(pressure);
            cached.image_attempt = cached.image_attempt.wrapping_add(1);
        } else {
            // Lower-priority automatic candidates cannot displace the images
            // already admitted. They stay available through Load preview.
            retire(cached, true);
        }
        let waiting =
            explicit && missing > 0 && cached.image_wait.as_ref().is_some_and(|wait| wait.retained);
        if evicted {
            sync_viewer(runtime);
        }
        return waiting.then_some(missing);
    }
    let cached = runtime.presentation_cache_mut().get_mut(key).unwrap();
    cached.image_source = None;
    cached.image_wait = None;
    cached.image_unavailable = matches!(loaded, Loaded::Unavailable | Loaded::Failed(_));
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
pub(super) fn subscriptions(runtime: &Runtime) -> Vec<Subscription<Message>> {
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
    managed: bool,
    path: String,
    label: String,
    /// The transcript's preview, drawn until the whole picture is read.
    preview: Option<iced::widget::image::Handle>,
    /// Every pixel, read while the entry is shown.
    full: Option<iced::widget::image::Handle>,
    /// Why the whole picture could not be read.
    error: Option<String>,
    /// The item the whole picture is read from; a device file is opened
    /// whole already.
    source: Option<Arc<chat::Item>>,
}
impl Entry {
    /// The viewer's entry for `item`, the picture at `position` of its
    /// gallery, borrowing the transcript's preview of it. A preview already
    /// holding every pixel is not read again.
    fn of(runtime: &Runtime, item: &Arc<chat::Item>, position: usize) -> Option<Self> {
        let ItemContent::Image {
            path, reference, ..
        } = &item.content
        else {
            return None;
        };
        let cached = runtime.presentation_cache().get(runtime.cache_key(item));
        let preview = cached.and_then(|cached| cached.image.clone());
        let whole = preview.is_some() && cached.is_some_and(|cached| cached.image_whole);
        Some(Self {
            id: runtime.cache_key(item).to_owned(),
            row: Some(runtime.row_target(item)),
            managed: reference.is_some(),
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
            full: preview.clone().filter(|_| whole),
            preview,
            error: None,
            source: Some(item.clone()),
        })
    }
    /// The entry's literal file path, for Copy image path. Managed snapshot
    /// paths are non-authority hints and inline data has no path.
    fn file_path(&self) -> Option<String> {
        if self.managed {
            return None;
        }
        clipboard::local_file(&self.path).map(|path| path.to_string_lossy().into_owned())
    }
    /// The pixels drawn for the entry now.
    fn shown(&self) -> Option<&iced::widget::image::Handle> {
        self.full.as_ref().or(self.preview.as_ref())
    }
}
#[derive(Clone)]
enum ViewerSource {
    Transcript(Arc<chat::Item>, Origin),
    Attachment(chat::Attachment),
    File(PathBuf, Origin),
}

impl ViewerSource {
    fn read(&self) -> Loaded {
        match self {
            Self::Transcript(item, origin) => load(item, origin, Fit::Full, DecodeAdmission::Wait),
            Self::Attachment(attachment) => attachment_preview(attachment),
            Self::File(path, origin) => load_file_with_request(
                path,
                origin,
                Fit::Full,
                DecodeAdmission::Wait,
                crate::device_service::request,
            ),
        }
    }
}

fn next_viewer_serial() -> u64 {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    SERIAL.fetch_add(1, Ordering::Relaxed)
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
    /// Whether the images are the transcript's own, which [`Self::refresh`]
    /// keeps up with, rather than one file a figure or device opened.
    from_transcript: bool,
    /// Where the conversation's pictures are read from.
    origin: Option<Origin>,
    /// The pending read or reveal ticket. Zero accepts no completion.
    serial: u64,
    /// The read of the shown entry's whole picture, stopped with the gallery.
    reading: Option<iced::task::Handle>,
    reload: Option<ViewerSource>,
    suspended: bool,
}
impl Gallery {
    pub(in crate::app) fn file(
        path: PathBuf,
        device: Option<&str>,
        handle: iced::widget::image::Handle,
    ) -> Self {
        Self {
            entries: vec![Entry {
                id: "file".into(),
                row: None,
                managed: false,
                // Keep non-UTF8 filenames and literal URL characters exact.
                path: Url::from_file_path(&path)
                    .map(|url| url.to_string())
                    .unwrap_or_default(),
                label: format!("{} · {}", device.unwrap_or("This device"), path.display()),
                preview: None,
                full: Some(handle),
                error: None,
                source: None,
            }],
            selected: 0,
            remote: device.is_some(),
            reset: 0,
            geometry: Default::default(),
            transcript: None,
            from_transcript: false,
            origin: None,
            serial: 0,
            reading: None,
            reload: None,
            suspended: false,
        }
    }
    /// A decoded figure opened from this transcript, with its resolved read
    /// source kept for a reveal after the pane releases its pixels.
    fn figure(
        transcript: Option<String>,
        path: PathBuf,
        origin: Origin,
        handle: iced::widget::image::Handle,
    ) -> Self {
        let mut gallery = Self::file(path.clone(), origin.device.as_deref(), handle);
        gallery.transcript = transcript;
        gallery.reload = Some(ViewerSource::File(path, origin));
        gallery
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
                managed: true,
                path: String::new(),
                label: attachment.label(),
                preview: None,
                full: Some(handle),
                error: None,
                source: None,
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
            reload: Some(ViewerSource::Attachment(attachment)),
            suspended: false,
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
            reload: None,
            suspended: false,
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
                        entry.full = entry.full.take().or(fresh.full);
                    }
                    entries.extend(entry);
                } else {
                    entries.extend(Entry::of(runtime, item, position));
                }
            }
        }
        self.entries = entries;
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
            entry.full = None;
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
    /// `host` shows is told when it is, or, the first time, that the read
    /// waits for memory, so previews can make room for it.
    pub(in crate::app) fn read(&mut self, host: ViewerHost) -> Task<Message> {
        self.read_whole(host, false)
    }
    fn read_whole(&mut self, host: ViewerHost, patient: bool) -> Task<Message> {
        let entry = &self.entries[self.selected];
        if self.suspended || entry.full.is_some() || entry.error.is_some() {
            return Task::none();
        }
        let source = if let Some(source) = &self.reload {
            source.clone()
        } else if let (Some(item), Some(origin)) = (&entry.source, &self.origin) {
            ViewerSource::Transcript(item.clone(), origin.clone())
        } else {
            return Task::none();
        };
        let serial = next_viewer_serial();
        self.serial = serial;
        let id = entry.id.clone();
        let (task, handle) = cosmic::task::future(async move {
            let loaded = loop {
                let source = source.clone();
                match worker(move || source.read()).await {
                    // Once previews have made what room they can, the reader
                    // asked for it, so it waits for the rest.
                    Loaded::Deferred(pressure) if patient => pressure.available().await,
                    loaded => break loaded,
                }
            };
            action(Action::ViewerLoaded(host, serial, id, loaded))
        })
        .abortable();
        self.reading = Some(handle.abort_on_drop());
        task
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
    pub(in crate::app) fn loaded(&mut self, serial: u64, id: &str, loaded: Loaded) {
        if !self.awaits(serial, id) {
            return;
        }
        let entry = &mut self.entries[self.selected];
        match loaded {
            Loaded::Ready(handle) => entry.full = Some(handle),
            Loaded::Failed(error) => entry.error = Some(error),
            Loaded::Unavailable | Loaded::Deferred(_) => {
                entry.error = Some("This image could not be read at full size.".into());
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
        if entry.source.is_some() {
            entry.full = None;
        }
        self.reading = None;
        self.serial = 0;
        self.selected = if forward {
            (self.selected + 1) % self.entries.len()
        } else {
            (self.selected + self.entries.len() - 1) % self.entries.len()
        };
        self.reset_view();
        // A picture that could not be read is tried again on return.
        self.entries[self.selected].error = None;
        self.read(host)
    }
    fn reset_view(&mut self) {
        self.reset = self.reset.wrapping_add(1);
        self.geometry.set(Default::default());
    }

    pub(super) fn url(&self) -> Option<Url> {
        self.entry_url(&self.entries[self.selected])
    }
    fn entry_url(&self, entry: &Entry) -> Option<Url> {
        // Managed snapshot paths are non-authority hints. The in-app viewer
        // owns verified pixels; never hand an unverified hint to another app.
        if entry.managed {
            return None;
        }
        let path = &entry.path;
        if Path::new(path).is_absolute() {
            (!self.remote)
                .then(|| Url::from_file_path(path).ok())
                .flatten()
        } else {
            Url::parse(path).ok().filter(|url| {
                matches!(url.scheme(), "http" | "https") || !self.remote && url.scheme() == "file"
            })
        }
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
            url: self.entry_url(entry),
        })
    }
    /// The viewer over the transcript of the conversation `target` shows,
    /// in a pane `width` wide whose trailing `clearance` belongs to a
    /// control floating over its corner, such as the inspector toggle. It
    /// holds the pane's keyboard while it is open (see [`viewer_focus`]);
    /// the composer below it keeps its own.
    pub(in crate::app) fn pane_view(
        &self,
        target: Target,
        width: f32,
        clearance: f32,
    ) -> Element<'_, Message> {
        let trailing = step::GAP_M.max(clearance);
        let [toolbar, label, canvas, hint] = self.parts(
            ViewerHost::Pane(target),
            width - step::GAP_M - trailing < COMPACT_TOOLBAR,
        );
        // The pane gives its keyboard to this holder while the viewer is
        // open (see `card_keyboard_focus`), so the arrows browse and Escape
        // closes the viewer. It takes no space, is no Tab stop and draws
        // nothing, so the image keeps its own pointer and cursor.
        let holder = widget::button::custom(iced::widget::Space::new())
            .id(viewer_focus(target.card))
            .padding(0)
            .class(cosmic::theme::Button::Custom {
                active: Box::new(|_, _| widget::button::Style::new()),
                disabled: Box::new(|_| widget::button::Style::new()),
                hovered: Box::new(|_, _| widget::button::Style::new()),
                pressed: Box::new(|_, _| widget::button::Style::new()),
            });
        let canvas = iced::widget::stack![canvas, holder]
            .width(Length::Fill)
            .height(Length::Fill);
        widget::column::with_children(vec![toolbar, label, canvas.into(), hint])
            .spacing(step::GAP_S)
            .padding(iced::Padding::from([step::GAP_S, step::GAP_M]).right(trailing))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }
    /// The viewer as a dialog over the workspace, for an image that no
    /// conversation shows. It answers Escape itself, so nothing focused
    /// beneath it can claim the key first.
    pub(in crate::app) fn dialog_view(&self) -> Element<'_, Message> {
        let host = ViewerHost::Dialog;
        let dialog = dialog_ui::overlay(
            dialog_ui::surface(
                widget::column::with_children(self.parts(host, false))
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
            .then(|| action(Action::CloseImage(host)))
        })
    }
    /// The toolbar, the image's label, the canvas and the gesture hint, each
    /// acting on the viewer `host` shows. A `compact` toolbar names its
    /// commands by icon and tooltip, so a narrow pane keeps all of them.
    fn parts(&self, host: ViewerHost, compact: bool) -> [Element<'_, Message>; 4] {
        let entry = &self.entries[self.selected];
        let image = entry
            .shown()
            .map(|handle| ImageRef::Viewer(host, handle.id()));
        let navigation = self.entries.len() > 1;
        let command = |glyph: Icon,
                       label: &'static str,
                       tip: crate::interaction::TipBody<'static>,
                       message: Option<Action>|
         -> Element<'_, Message> {
            if compact {
                crate::ui_controls::icon_button(glyph, tip)
                    .on_press_maybe(message.map(action))
                    .into()
            } else {
                crate::interaction::tooltip(
                    crate::ui_controls::button::secondary(label)
                        .on_press_maybe(message.map(action)),
                    tip,
                )
            }
        };
        // A lone image has nothing to browse to, so it draws no "1 / 1"
        // between two arrows that could never be pressed.
        let mut toolbar = Vec::with_capacity(9);
        if navigation {
            toolbar.extend([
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
            ]);
        }
        toolbar.extend([
            iced::widget::Space::new().width(Length::Fill).into(),
            command(
                Icon::Copy,
                "Copy",
                crate::interaction::RichTip::new("Copy image")
                    .shortcut(copy_chord())
                    .into(),
                image.map(|image| Action::Image(image, ImageCommand::Copy)),
            ),
            command(
                Icon::Compress,
                "Fit",
                "Fit the image to the viewer".into(),
                Some(Action::ImageFit(host)),
            ),
            command(
                Icon::PopOut,
                "Open externally",
                "Open in another app".into(),
                self.url().map(|_| Action::ImageExternal(host)),
            ),
            icon(
                Icon::Close,
                crate::interaction::RichTip::new("Close image").shortcut("Escape"),
                true,
                Action::CloseImage(host),
            ),
        ]);
        let toolbar = widget::row::with_children(toolbar)
            .spacing(step::GAP_S)
            .align_y(iced::Alignment::Center);
        let canvas: Element<'_, Message> = match (entry.shown(), image) {
            (Some(handle), Some(image)) => {
                let viewer: Element<'_, Message> = iced::widget::image::Viewer::new(handle.clone())
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .content_fit(iced::ContentFit::Contain)
                    .min_scale(0.1)
                    .max_scale(20.0)
                    .into();
                crate::interaction::context_menu(
                    canvas::resettable(self.reset, self.geometry.clone(), viewer),
                    clipboard::menu(
                        image,
                        entry.file_path().is_some(),
                        self.entry_url(entry).is_some(),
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
        [toolbar.into(), label, canvas, {
            let copy = copy_chord();
            let copy = [copy.as_str()];
            let browse = ["Left", "Right"];
            let mut hints: Vec<(&[&str], &str)> = Vec::with_capacity(2);
            if self.entries.len() > 1 {
                hints.push((&browse, "browse"));
            }
            hints.push((&copy, "copy"));
            widget::row::with_children(vec![
                design::caption("Scroll to zoom · Drag to pan").into(),
                crate::interaction::key_hints(hints),
            ])
            .spacing(space::M)
            .align_y(iced::Alignment::Center)
            .into()
        }]
    }
}

/// The chord that copies the image: the platform's command key with C.
fn copy_chord() -> String {
    format!("{}+C", crate::settings::ModifierNames::CURRENT.primary)
}

/// Below this width of its row the viewer's toolbar names its commands by
/// icon: their labels and the navigation no longer fit on one line.
const COMPACT_TOOLBAR: f32 = 488.0;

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
    fn image_viewer_mut(&mut self, host: ViewerHost) -> Option<&mut Gallery> {
        match host {
            ViewerHost::Pane(target) => self.chat_runtime_mut(target)?.image_viewer.as_mut(),
            ViewerHost::Dialog => self.chat_ui.image_dialog.as_mut(),
        }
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
                runtime.show_image(gallery);
                // The keyboard moves to the viewer, as a press on the image
                // would leave it, unless the pane doesn't hold it.
                Some(Task::batch([read, self.focus_image_viewer(target)]))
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
            Action::CloseImage(host) => {
                match host {
                    ViewerHost::Pane(target) => {
                        let runtime = self.chat_runtime_mut(target)?;
                        runtime.image_viewer = None;
                        // Its controls go with it, so the keyboard returns
                        // to the pane's own: the composer, usually.
                        if self.card_holds_keyboard(target.card) {
                            return Some(
                                iced::widget::operation::focus(
                                    self.card_keyboard_focus(target.card),
                                )
                                .map(cosmic::Action::App),
                            );
                        }
                    }
                    ViewerHost::Dialog => self.chat_ui.image_dialog = None,
                }
                Some(Task::none())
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
                Some(read)
            }
            // The reader asked for the whole picture, so, like a preview they
            // asked for, it outranks the previews transcripts read on their
            // own: theirs go, the pane's own last, until it fits.
            Action::ViewerLoaded(host, serial, ref id, Loaded::Deferred(ref pressure)) => {
                if !self
                    .image_viewer(host)
                    .is_some_and(|gallery| gallery.awaits(serial, id))
                {
                    return Some(Task::none());
                }
                if pressure.retained {
                    let own = match host {
                        ViewerHost::Pane(target) => Some(target),
                        ViewerHost::Dialog => None,
                    };
                    let mut missing = pressure.missing();
                    let mut panes: Vec<_> = self
                        .cards
                        .values_mut()
                        .filter_map(|card| match card {
                            CardRuntime::Chat(runtime) => Some(runtime),
                            _ => None,
                        })
                        .collect();
                    panes.sort_by_key(|runtime| Some(runtime.target) == own);
                    for runtime in panes {
                        if missing == 0 {
                            break;
                        }
                        missing = evict_ready(runtime, missing);
                    }
                }
                Some(
                    self.image_viewer_mut(host)
                        .map_or_else(Task::none, |gallery| gallery.read_whole(host, true)),
                )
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
            // The file opens elsewhere whether or not its pixels decoded
            // here: one too large to show is exactly the one to open
            // externally.
            Action::ImageExternal(host) => {
                Some(match self.image_viewer(host).and_then(Gallery::url) {
                    Some(url) => cosmic::task::future(async move {
                        Message::ExternalLinkOpened(open_external(url).await)
                    }),
                    None => Task::none(),
                })
            }
            _ => None,
        }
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
        let card = self.workspace.focused()?;
        if !self.card_holds_keyboard(card) {
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        runtime.image_viewer.as_ref()?;
        self.image_key(ViewerHost::Pane(runtime.target), event)
    }
    /// What `event` does in the open viewer `host`: Left and Right browse,
    /// Ctrl+C copies the image shown and Escape closes a pane's viewer. The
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
            repeat,
            ..
        } = event
        else {
            return None;
        };
        let image = self.image_viewer(host)?.selected_image(host);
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
            // Layout-independent, like the other primary-modifier chords.
            Key::Character(_)
                if crate::settings::primary_alone(
                    modifiers.control(),
                    modifiers.alt(),
                    modifiers.logo(),
                ) && !modifiers.shift()
                    && crate::interaction::latin_key(key, *physical_key) == Some('c') =>
            {
                // A held chord copies once.
                if *repeat {
                    return Some((Task::none(), Projection::Unchanged));
                }
                // Nothing is copied while the picture is still being read.
                Some(match image {
                    Some(image) => (
                        self.image_command(image, ImageCommand::Copy),
                        Projection::Full,
                    ),
                    None => (Task::none(), Projection::Unchanged),
                })
            }
            _ => None,
        }
    }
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
                design::caption(
                    cached
                        .image_error
                        .clone()
                        .unwrap_or_else(|| format!("{label} · Preview unavailable")),
                )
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

#[cfg(test)]
pub(super) fn deferred_for_test() -> Loaded {
    Loaded::Deferred(Pressure {
        resource: Arc::new(tokio::sync::Semaphore::new(0)),
        permits: 1,
        retained: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn image_headers_bound_pixel_memory_and_reject_invalid_data() {
        let mut bytes = Vec::new();
        image::write_buffer_with_format(
            &mut std::io::Cursor::new(&mut bytes),
            &[0, 0, 0, 255],
            1,
            1,
            image::ExtendedColorType::Rgba8,
            image::ImageFormat::Png,
        )
        .unwrap();
        assert!(bytes_handle(bytes).is_some());
        assert!(bytes_handle(b"not an image".to_vec()).is_none());
        // GIF dimensions live in the small logical-screen header. This needs
        // no huge pixel buffer to check a highly compressed image's bound.
        let huge = b"GIF89a\xff\xff\xff\xff\x00\x00\x00;";
        assert!(bytes_handle(huge.to_vec()).is_none());
    }
    fn png() -> Vec<u8> {
        let mut bytes = Vec::new();
        image::write_buffer_with_format(
            &mut std::io::Cursor::new(&mut bytes),
            &[1, 2, 3, 255],
            1,
            1,
            image::ExtendedColorType::Rgba8,
            image::ImageFormat::Png,
        )
        .unwrap();
        bytes
    }
    fn image_item(path: String) -> chat::Item {
        chat::Item {
            id: "image".into(),
            role: chat::Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Image {
                path,
                description: "Fixture".into(),
                reference: None,
            },
        }
    }
    #[test]
    fn managed_remote_preview_uses_backend_receipt_across_different_roots_and_never_local_hint() {
        chat::attachment_assets::with_test_image(|backend_image| {
            let ui_root = tempfile::tempdir().unwrap();
            let ui_hint = ui_root.path().join("coincident-image.png");
            let ui_pixels = png();
            std::fs::write(&ui_hint, &ui_pixels).unwrap();
            assert_ne!(backend_image.path.parent(), Some(ui_root.path()));
            let backend_bytes = std::fs::read(&backend_image.path).unwrap();
            let expected = image::load_from_memory(&backend_bytes)
                .unwrap()
                .into_rgba8()
                .into_raw();
            assert_ne!(
                expected,
                image::load_from_memory(&ui_pixels)
                    .unwrap()
                    .into_rgba8()
                    .into_raw()
            );
            let reference = backend_image.reference.as_ref().unwrap();
            let mut item = image_item(ui_hint.to_string_lossy().into_owned());
            if let ItemContent::Image {
                reference: slot, ..
            } = &mut item.content
            {
                *slot = Some(reference.clone());
            }
            let origin = Origin {
                root: ui_root.path().into(),
                child: false,
                device: Some("backend-with-another-home".into()),
            };
            let loaded = load_with_request(&item, &origin, |operation| {
                let crate::device_service::Operation::ReadImageAsset { reference: sent } =
                    operation
                else {
                    panic!("managed preview must not send any caller path");
                };
                assert_eq!(&sent, reference);
                chat::attachment_assets::read(&sent, crate::device_service::MAX_DEVICE_IMAGE_BYTES)
                    .map(crate::device_service::Reply::Image)
            });
            let Loaded::Ready(iced::widget::image::Handle::Rgba { pixels, .. }) = loaded else {
                panic!("valid backend receipt bytes must decode");
            };
            assert_eq!(pixels.as_ref(), expected.as_slice());
            let mut foreign = reference.clone();
            foreign.device = uuid::Uuid::new_v4();
            if let ItemContent::Image {
                reference: slot, ..
            } = &mut item.content
            {
                *slot = Some(foreign);
            }
            let loaded = load_with_request(&item, &origin, |operation| {
                let crate::device_service::Operation::ReadImageAsset { reference } = operation
                else {
                    panic!("no path fallback");
                };
                chat::attachment_assets::read(
                    &reference,
                    crate::device_service::MAX_DEVICE_IMAGE_BYTES,
                )
                .map(crate::device_service::Reply::Image)
            });
            assert!(matches!(loaded, Loaded::Failed(error) if error.contains("device")));
            assert_eq!(
                std::fs::read(ui_hint).unwrap(),
                ui_pixels,
                "foreign receipt never opens or mutates coincident UI pixels"
            );
        });
    }

    #[test]
    fn remote_preview_never_reads_same_named_local_pixels_or_falls_back_after_failure() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("same-path.png");
        std::fs::write(&path, png()).unwrap();
        let origin = Origin {
            root: directory.path().into(),
            child: false,
            device: Some("fixture-device".into()),
        };
        let item = image_item(path.to_string_lossy().into_owned());
        let failed = load_with_request(&item, &origin, |operation| {
            assert!(
                matches!(operation, crate::device_service::Operation::ReadImage { root, path: sent }
                if root == directory.path() && sent == path)
            );
            Err("file missing on device".into())
        });
        assert!(
            matches!(failed, Loaded::Failed(error) if error.contains("same-path.png")
            && error.contains("fixture-device") && error.contains("file missing on device"))
        );
        // A reachable older daemon returning an unsupported reply is equally
        // unable to authorize pixels from this computer's identically named file.
        assert!(
            matches!(load_with_request(&item, &origin, |_| Ok(crate::device_service::Reply::Saved)),
            Loaded::Failed(error) if error.contains("cagents device update"))
        );
        let invalid_remote = load_with_request(&item, &origin, |_| {
            Ok(crate::device_service::Reply::Image(
                b"not remote pixels".to_vec(),
            ))
        });
        assert!(matches!(invalid_remote, Loaded::Failed(_)));
        assert!(matches!(
            load_with_request(&item, &origin, |_| Ok(crate::device_service::Reply::Image(
                png()
            ))),
            Loaded::Ready(_)
        ));
    }
    #[test]
    fn explicit_device_image_links_keep_exact_paths_pixels_and_gallery_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("界 #% literal-*.PNG");
        std::fs::write(&path, png()).unwrap();
        let mut remote = Vec::new();
        image::write_buffer_with_format(
            &mut std::io::Cursor::new(&mut remote),
            &[3, 240, 3, 255],
            1,
            1,
            image::ExtendedColorType::Rgba8,
            image::ImageFormat::Png,
        )
        .unwrap();
        let origin = Origin {
            root: "/".into(),
            child: false,
            device: Some("FW16 fixture".into()),
        };
        let Loaded::Ready(handle) = load_file_with_request(
            &path,
            &origin,
            Fit::Full,
            DecodeAdmission::Wait,
            |operation| {
                assert!(
                    matches!(operation, crate::device_service::Operation::ReadImage { root, path: sent }
                if root == Path::new("/") && sent == path)
                );
                Ok(crate::device_service::Reply::Image(remote))
            },
        ) else {
            panic!("real remote PNG should decode")
        };
        let iced::widget::image::Handle::Rgba { pixels, .. } = &handle else {
            panic!("decoded pixels")
        };
        assert_eq!(
            pixels.as_ref(),
            &[3, 240, 3, 255],
            "remote pixels must win over the actual different local file"
        );
        let remote = Gallery::file(path.clone(), Some("FW16 fixture"), handle.clone());
        assert!(
            remote.url().is_none(),
            "a remote file cannot launch a local viewer"
        );
        assert!(remote.entries[0].label.contains("FW16 fixture"));
        let local = Gallery::file(path.clone(), None, handle.clone());
        assert!(!remote.entries[0].managed && !local.entries[0].managed);
        assert_eq!(local.url().unwrap().to_file_path().unwrap(), path);

        use std::os::unix::ffi::OsStringExt;
        let opaque = directory
            .path()
            .join(std::ffi::OsString::from_vec(b"image-\xff.png".to_vec()));
        let gallery = Gallery::file(opaque.clone(), None, handle);
        assert_eq!(
            gallery.url().unwrap().to_file_path().unwrap(),
            opaque,
            "file URLs retain non-UTF8 names without a lossy round trip"
        );
    }
    #[test]
    fn concrete_local_names_use_conversation_cwd_and_unknown_child_cwd_fails_closed() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("cwd");
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        std::fs::write(cwd.join("docs/image.png"), png()).unwrap();
        std::fs::write(directory.path().join("image.png"), png()).unwrap();
        let origin = Origin {
            root: cwd,
            child: false,
            device: None,
        };
        let item = image_item("docs/image.png".into());
        assert!(matches!(
            load_with_request(&item, &origin, |_| panic!(
                "local preview must not request device transport"
            )),
            Loaded::Ready(_)
        ));
        let child = Origin {
            child: true,
            ..origin.clone()
        };
        assert!(
            matches!(load_with_request(&item, &child, |_| panic!("unknown child cwd must not be requested")),
            Loaded::Failed(error) if error.contains("child conversation's working directory"))
        );
        assert!(matches!(
            load(
                &image_item("../image.png".into()),
                &origin,
                Fit::Full,
                DecodeAdmission::Wait
            ),
            Loaded::Ready(_)
        ));
        for path in ["docs/image-*.png", "docs/image-{a,b}.png"] {
            assert!(matches!(
                load(
                    &image_item(path.into()),
                    &origin,
                    Fit::Full,
                    DecodeAdmission::Wait
                ),
                Loaded::Failed(_)
            ));
        }
    }
    #[test]
    fn inline_images_do_not_consult_any_device_filesystem() {
        let origin = Origin {
            root: "/unavailable".into(),
            child: true,
            device: Some("remote".into()),
        };
        let path = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png())
        );
        assert!(matches!(
            load_with_request(&image_item(path), &origin, |_| panic!(
                "inline images have no file owner"
            )),
            Loaded::Ready(_)
        ));
    }

    #[tokio::test]
    async fn external_image_open_checks_the_exact_file_before_launching_a_viewer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tree-real-*.png");
        let url = Url::from_file_path(&path).unwrap();
        let error = open_external_with(url.clone(), |_| async {
            panic!("a missing pattern must never reach a viewer")
        })
        .await
        .unwrap_err();
        assert!(error.contains("tree-real-*.png") && error.contains("Paths are literal"));
        std::fs::write(&path, png()).unwrap();
        open_external_with(url, |found| async move {
            assert_eq!(
                found.to_file_path().unwrap(),
                path,
                "literal metacharacters are preserved"
            );
            Ok(())
        })
        .await
        .unwrap();
        let folder = Url::from_file_path(directory.path()).unwrap();
        assert!(
            open_external_with(folder, |_| async { panic!("a directory is not an image") })
                .await
                .is_err()
        );
    }

    #[test]
    fn managed_gallery_cannot_open_a_different_local_hint_externally() {
        chat::attachment_assets::with_test_image(|backend_image| {
            let display = tempfile::tempdir().unwrap();
            let hint = display.path().join("coincident.png");
            std::fs::write(&hint, png()).unwrap();
            let backend_bytes = std::fs::read(&backend_image.path).unwrap();
            assert_ne!(backend_bytes, png());
            let mut app = crate::app::tests::context_inspector_test_app(false);
            drop(app.new_native_chat(Provider::Codex, Some(display.path().into())));
            let card = app.workspace.focused().unwrap();
            let CardRuntime::Chat(runtime) = app.cards.get_mut(&card).unwrap() else {
                panic!("draft chat");
            };
            let mut item = image_item(hint.to_string_lossy().into_owned());
            if let ItemContent::Image { reference, .. } = &mut item.content {
                *reference = backend_image.reference.clone();
            }
            let item = Arc::new(item);
            let mut snapshot = (*runtime.snapshot).clone();
            snapshot.items = vec![item.clone()];
            runtime.snapshot = Arc::new(snapshot);
            let mut cached =
                CachedItem::new(&item.content, crate::settings::EditorSyntaxTheme::Auto);
            cached.image = bytes_handle(backend_bytes);
            runtime.cache.insert(item.id.clone(), cached);
            let gallery = Gallery::new(runtime, &item.id).unwrap();
            assert!(gallery.entries[0].managed);
            assert!(
                gallery.url().is_none(),
                "verified internal pixels must never authorize a coincident external hint"
            );
        });
    }

    #[test]
    fn opening_a_picture_with_a_shared_id_keeps_the_clicked_occurrence() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.new_native_chat(Provider::Codex, Some(PathBuf::from("/fixture"))));
        let card = app.workspace.focused().unwrap();
        let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
            panic!("draft chat")
        };
        let target = runtime.target;
        let first = Arc::new(image_item("/fixture/first.png".into()));
        let second = Arc::new(image_item("/fixture/second.png".into()));
        let mut snapshot = (*runtime.snapshot).clone();
        snapshot.items = vec![first.clone()];
        let snapshot = Arc::new(snapshot);
        runtime.prepare_transcript_cache(&snapshot);
        runtime.snapshot = snapshot;
        runtime.visible.store(true, Ordering::Relaxed);
        let row = runtime.row_target(&first);
        request(runtime, &first.id);
        drop(app.image_viewer_action(&Action::OpenImage(target, row.clone())));
        let path = |app: &Cagents| {
            let gallery = app.image_viewer(ViewerHost::Pane(target)).unwrap();
            gallery.entries[gallery.selected].path.clone()
        };
        assert_eq!(path(&app), "/fixture/first.png");

        // A later publication gives the second picture the old cache key.
        let runtime = app.chat_runtime_mut(target).unwrap();
        let mut snapshot = (*runtime.snapshot).clone();
        snapshot.items.push(second.clone());
        let snapshot = Arc::new(snapshot);
        runtime.prepare_transcript_cache(&snapshot);
        runtime.snapshot = snapshot;
        let second_key = runtime.cache_key(&second).to_owned();
        let replacement = bytes_handle(png()).unwrap();
        let cached = runtime.cache.get_mut(&second_key).unwrap();
        cached.image = Some(replacement);
        cached.image_whole = true;
        sync(runtime);
        assert!(runtime.preview_requested(&first));
        assert!(!runtime.preview_requested(&second));
        let gallery = runtime.image_viewer.as_ref().unwrap();
        assert!(gallery.entries[gallery.selected].preview.is_none());
        assert_eq!(path(&app), "/fixture/first.png");
        drop(app.image_viewer_action(&Action::OpenImage(target, row.clone())));
        assert_eq!(path(&app), "/fixture/first.png");
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot).items.remove(0);
        assert!(
            app.image_viewer_action(&Action::OpenImage(target, row))
                .is_none()
        );
        assert_eq!(path(&app), "/fixture/first.png");
    }

    #[test]
    fn inline_image_gallery_never_offers_a_filesystem_external_link() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.new_native_chat(Provider::Codex, Some(PathBuf::from("/tmp/gallery"))));
        let card = app.workspace.focused().unwrap();
        let CardRuntime::Chat(runtime) = app.cards.get_mut(&card).unwrap() else {
            panic!("draft chat")
        };
        let path = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png())
        );
        let item = Arc::new(image_item(path.clone()));
        let mut snapshot = (*runtime.snapshot).clone();
        snapshot.items = vec![item.clone()];
        runtime.snapshot = Arc::new(snapshot);
        let mut cached = CachedItem::new(&item.content, crate::settings::EditorSyntaxTheme::Auto);
        cached.image = bytes_handle(png());
        runtime.cache.insert(item.id.clone(), cached);
        let gallery = Gallery::new(runtime, &item.id).unwrap();
        assert_eq!(gallery.entries[0].path, path);
        assert!(
            gallery.url().is_none(),
            "inline pixels are not a local filename"
        );
    }
    #[test]
    fn file_preview_rejects_fifos_without_waiting_for_a_writer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("provider-image");
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (sender, receiver) = std::sync::mpsc::channel();
        let task = std::thread::spawn(move || {
            sender.send(read_file(path.to_str().unwrap())).unwrap();
        });
        assert!(
            receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("FIFO preview must not block")
                .is_none()
        );
        task.join().unwrap();
        assert!(read_file(directory.path().to_str().unwrap()).is_none());
    }
    #[test]
    fn file_preview_retains_the_validated_bytes_after_path_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("image.png");
        let original = png();
        std::fs::write(&path, &original).unwrap();
        let bytes = read_file(path.to_str().unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"different bytes after validation").unwrap();
        let Loaded::Ready(iced::widget::image::Handle::Rgba {
            width,
            height,
            pixels: actual,
            ..
        }) = bounded_handle(bytes, &Budget::new(1024, 4))
        else {
            panic!("file previews must retain bytes, never reopen paths")
        };
        assert_eq!((width, height), (1, 1));
        assert_eq!(actual.as_ref(), &[1, 2, 3, 255]);
    }
    #[test]
    fn composer_thumbnail_retains_only_small_exact_rgba_and_immutable_pixels() {
        let mut bytes = Vec::new();
        image::write_buffer_with_format(
            &mut std::io::Cursor::new(&mut bytes),
            &vec![127; 512 * 256 * 4],
            512,
            256,
            image::ExtendedColorType::Rgba8,
            image::ImageFormat::Png,
        )
        .unwrap();
        let budget = Budget::new(bytes.len(), 128 * 128 * 4);
        let Loaded::Ready(handle) = bounded_handle_size(bytes.clone(), &budget, Some(128)) else {
            panic!("thumbnail fits although full pixels do not fit retained budget")
        };
        let iced::widget::image::Handle::Rgba {
            width,
            height,
            pixels,
            ..
        } = &handle
        else {
            panic!("renderer must not open a path or decode bytes")
        };
        assert_eq!((*width, *height), (128, 64));
        assert_eq!(pixels.as_ref().len(), 128 * 64 * 4);
        assert!(pixels.as_ref().iter().all(|byte| *byte == 127));
        assert_eq!(budget.pixels.available_permits(), 128 * 64 * 4);
        assert_eq!(budget.encoded.available_permits(), bytes.len());
        assert_eq!(budget.decode.available_permits(), DECODE_BUDGET);
        let retained = handle.clone();
        drop(handle);
        assert_eq!(budget.pixels.available_permits(), 128 * 64 * 4);
        drop(retained);
        assert_eq!(budget.pixels.available_permits(), 128 * 128 * 4);
    }
    #[test]
    fn composer_thumbnail_rejects_fifo_and_reads_exact_file_names() {
        #[cfg(target_os = "linux")]
        use std::os::unix::ffi::OsStringExt;
        let directory = tempfile::tempdir().unwrap();
        let fifo = directory.path().join("fifo.png");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (sender, receiver) = std::sync::mpsc::channel();
        let task = std::thread::spawn(move || sender.send(thumbnail(&fifo)).unwrap());
        assert!(matches!(
            receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("FIFO thumbnail cannot block"),
            Loaded::Unavailable
        ));
        task.join().unwrap();
        #[cfg(target_os = "linux")]
        let filename = std::ffi::OsString::from_vec(b"image-\xff.png".to_vec());
        #[cfg(target_os = "macos")] // APFS requires valid UTF-8 filenames.
        let filename = std::ffi::OsString::from("image-雪.png");
        let path = directory.path().join(filename);
        std::fs::write(&path, png()).unwrap();
        let budget = Budget::new(ENCODED_BUDGET, PIXEL_BUDGET);
        assert!(matches!(
            thumbnail_with_budget(&path, &budget),
            Loaded::Ready(iced::widget::image::Handle::Rgba {
                width: 1,
                height: 1,
                ..
            })
        ));
    }
    #[test]
    fn image_budget_covers_every_handle_clone_and_releases_after_the_last() {
        let bytes = png();
        let budget = Budget::new(bytes.len(), 4);
        let Loaded::Ready(handle) = bounded_handle(bytes.clone(), &budget) else {
            panic!("first image fits")
        };
        let retained = handle.clone();
        drop(handle);
        assert!(matches!(
            bounded_handle(bytes.clone(), &budget),
            Loaded::Deferred(_)
        ));
        assert_eq!(budget.encoded.available_permits(), bytes.len());
        assert_eq!(budget.pixels.available_permits(), 0);
        drop(retained);
        assert_eq!(budget.encoded.available_permits(), bytes.len());
        assert_eq!(budget.pixels.available_permits(), 4);
        assert!(matches!(
            bounded_handle(bytes.clone(), &budget),
            Loaded::Ready(_)
        ));
        // Failed pixel reservation must return its encoded-byte reservation.
        let budget = Budget::new(bytes.len(), 3);
        assert!(matches!(
            bounded_handle(bytes.clone(), &budget),
            Loaded::Deferred(_)
        ));
        assert_eq!(budget.encoded.available_permits(), bytes.len());
        assert_eq!(budget.pixels.available_permits(), 3);
    }
    #[test]
    fn decoded_preview_preserves_all_pinned_exif_orientations() {
        let mut jpeg = Vec::new();
        image::write_buffer_with_format(
            &mut std::io::Cursor::new(&mut jpeg),
            &[
                255, 0, 0, 0, 0, 255, 0, 255, 0, 255, 255, 0, 0, 255, 255, 255, 0, 255,
            ],
            2,
            3,
            image::ExtendedColorType::Rgb8,
            image::ImageFormat::Jpeg,
        )
        .unwrap();
        for orientation in 1..=8 {
            // APP1 Exif: little-endian TIFF with one SHORT Orientation entry.
            let mut exif =
                *b"Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
            exif[24] = orientation;
            let mut oriented = jpeg[..2].to_vec();
            oriented.extend_from_slice(&[0xff, 0xe1]);
            oriented.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
            oriented.extend_from_slice(&exif);
            oriented.extend_from_slice(&jpeg[2..]);
            let expected = iced::advanced::graphics::image::load(
                &iced::widget::image::Handle::from_bytes(oriented.clone()),
            )
            .unwrap();
            let Loaded::Ready(iced::widget::image::Handle::Rgba {
                width,
                height,
                pixels,
                ..
            }) = bounded_handle(oriented.clone(), &Budget::new(1024, 24))
            else {
                panic!("valid oriented JPEG must decode in the worker")
            };
            assert_eq!(
                (width, height),
                expected.dimensions(),
                "orientation {orientation}"
            );
            assert_eq!(
                pixels.as_ref(),
                expected.as_raw().as_ref(),
                "orientation {orientation}"
            );
            let Loaded::Ready(iced::widget::image::Handle::Rgba {
                width,
                height,
                pixels,
                ..
            }) = bounded_handle_size(oriented, &Budget::new(1024, 24), Some(128))
            else {
                panic!("small oriented thumbnail must fit without upscaling")
            };
            assert_eq!((width, height), expected.dimensions());
            assert_eq!(pixels.as_ref(), expected.as_raw().as_ref());
        }
    }
    #[test]
    fn decoded_preview_converts_high_depth_pixels_and_releases_transient_leases() {
        let mut bytes = Vec::new();
        image::write_buffer_with_format(
            &mut std::io::Cursor::new(&mut bytes),
            &[65535u16, 0, 0, 65535]
                .into_iter()
                .flat_map(u16::to_ne_bytes)
                .collect::<Vec<_>>(),
            1,
            1,
            image::ExtendedColorType::Rgba16,
            image::ImageFormat::Png,
        )
        .unwrap();
        let budget = Budget::new(bytes.len(), 4);
        let Loaded::Ready(iced::widget::image::Handle::Rgba { pixels, .. }) =
            bounded_handle(bytes.clone(), &budget)
        else {
            panic!("16-bit PNG must produce an already decoded RGBA handle")
        };
        assert_eq!(pixels.as_ref(), &[255, 0, 0, 255]);
        assert_eq!(budget.encoded.available_permits(), bytes.len());
        assert_eq!(budget.decode.available_permits(), DECODE_BUDGET);
        assert_eq!(budget.pixels.available_permits(), 0);
        drop(pixels);
        assert_eq!(budget.pixels.available_permits(), 4);
        let mut budget = Budget::new(bytes.len(), 4);
        budget.decode = Arc::new(tokio::sync::Semaphore::new(15));
        assert!(matches!(
            bounded_handle(bytes.clone(), &budget),
            Loaded::Deferred(_)
        ));
        assert_eq!(budget.encoded.available_permits(), bytes.len());
        assert_eq!(budget.pixels.available_permits(), 4);
        assert_eq!(budget.decode.available_permits(), 15);
        let budget = Budget::new(1024, 4);
        assert!(matches!(
            bounded_handle(png()[..40].to_vec(), &budget),
            Loaded::Unavailable
        ));
        assert_eq!(budget.encoded.available_permits(), 1024);
        assert_eq!(budget.pixels.available_permits(), 4);
        assert_eq!(budget.decode.available_permits(), DECODE_BUDGET);
    }
    #[test]
    fn preview_admits_both_budgets_before_parsing_an_image() {
        let bytes = b"invalid image";
        let no_encoded = Budget::new(0, 4);
        let loaded = bounded_handle(bytes.to_vec(), &no_encoded);
        assert!(matches!(loaded, Loaded::Deferred(pressure)
            if Arc::ptr_eq(&pressure.resource, &no_encoded.encoded)));

        let busy = Budget::new(bytes.len(), 4);
        let permit = busy.block_decoder();
        let loaded = bounded_handle(bytes.to_vec(), &busy);
        assert!(matches!(loaded, Loaded::Deferred(pressure)
            if Arc::ptr_eq(&pressure.resource, &busy.decode)));
        assert_eq!(busy.encoded.available_permits(), bytes.len());
        drop(permit);
        assert!(matches!(
            bounded_handle(bytes.to_vec(), &busy),
            Loaded::Unavailable
        ));
    }

    #[test]
    fn explicit_decode_waits_for_transient_work_but_not_retained_pixels() {
        let bytes = png();
        for capacity in [0, 4] {
            let budget = Budget::new(bytes.len(), capacity);
            let permit = budget.block_decoder();
            let (started, start) = std::sync::mpsc::channel();
            let (finished, finish) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    started.send(()).unwrap();
                    let loaded =
                        decode_handle(&bytes, &budget, None, bytes.len(), DecodeAdmission::Wait);
                    finished.send(loaded).unwrap();
                });
                start.recv().unwrap();
                assert!(matches!(
                    finish.recv_timeout(std::time::Duration::from_millis(50)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ));
                drop(permit);
                let loaded = finish
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap();
                match capacity {
                    0 => assert!(matches!(loaded, Loaded::Deferred(pressure) if pressure.retained)),
                    _ => assert!(matches!(loaded, Loaded::Ready(_))),
                }
            });
            assert_eq!(budget.encoded.available_permits(), bytes.len());
            assert_eq!(budget.decode.available_permits(), DECODE_BUDGET);
        }
    }

    #[test]
    fn png_pixel_product_is_checked_before_metadata() {
        let mut bytes = png();
        // 4096 × 4097 RGBA8 IHDR and its CRC. The pinned decoder can read
        // the header without reading any of the existing pixel data.
        bytes[16..33].copy_from_slice(&[
            0, 0, 16, 0, 0, 0, 16, 1, 8, 6, 0, 0, 0, 0x39, 0xff, 0xf7, 0xb2,
        ]);
        assert_eq!(
            image::ImageReader::with_format(std::io::Cursor::new(&bytes), image::ImageFormat::Png)
                .into_dimensions()
                .unwrap(),
            (4096, 4097)
        );
        assert!(decode::decoder(&bytes).is_none());
    }

    #[test]
    fn ico_png_decodes_only_the_selected_entry_bytes() {
        let mut bytes = Vec::new();
        image::write_buffer_with_format(
            &mut std::io::Cursor::new(&mut bytes),
            &[1, 2, 3, 255],
            1,
            1,
            image::ExtendedColorType::Rgba8,
            image::ImageFormat::Ico,
        )
        .unwrap();
        assert!(matches!(
            bounded_handle(bytes.clone(), &Budget::new(1024, 4)),
            Loaded::Ready(_)
        ));
        // The same PNG signature is present but its image is outside the
        // entry's declared range.
        for length in [7u32, 8] {
            bytes[14..18].copy_from_slice(&length.to_le_bytes());
            assert!(decode::decoder(&bytes).is_none());
            assert!(matches!(
                bounded_handle(bytes.clone(), &Budget::new(1024, 4)),
                Loaded::Unavailable
            ));
        }
    }

    #[test]
    fn file_preview_rejects_compressed_bytes_over_the_bound() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("too-large.png");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(chat::MAX_INLINE_IMAGE_BYTES as u64 + 1)
            .unwrap();
        assert!(read_file(path.to_str().unwrap()).is_none());
        assert!(matches!(
            bounded_handle(vec![0; chat::MAX_INLINE_IMAGE_BYTES + 1], budget()),
            Loaded::Unavailable
        ));
    }
    #[test]
    fn gallery_navigation_wraps_and_resets_pan_and_zoom() {
        let entry = |id: &str| Entry {
            id: id.into(),
            row: None,
            managed: false,
            path: format!("/fixture/{id}.png"),
            label: id.into(),
            preview: None,
            full: Some(iced::widget::image::Handle::from_rgba(
                1,
                1,
                vec![0, 0, 0, 255],
            )),
            error: None,
            source: None,
        };
        let mut gallery = Gallery {
            entries: vec![entry("a"), entry("b")],
            selected: 0,
            remote: false,
            reset: 0,
            geometry: Default::default(),
            transcript: None,
            from_transcript: false,
            origin: None,
            serial: 1,
            reading: None,
            reload: None,
            suspended: false,
        };
        gallery.entries[1].id = gallery.entries[0].id.clone();
        drop(gallery.next(ViewerHost::Dialog, false));
        assert_eq!(gallery.selected, 1);
        assert_eq!(gallery.reset, 1);
        gallery.loaded(1, "a", Loaded::Failed("old decode".into()));
        assert!(gallery.entries[1].error.is_none());
        drop(gallery.next(ViewerHost::Dialog, true));
        assert_eq!(gallery.selected, 0);
        assert_eq!(gallery.url().unwrap().as_str(), "file:///fixture/a.png");
        // A lone picture has nowhere to go: its zoom and pixels stay.
        gallery.entries.truncate(1);
        drop(gallery.next(ViewerHost::Dialog, true));
        assert_eq!((gallery.selected, gallery.reset), (0, 2));
        assert!(gallery.entries[0].full.is_some());
        gallery.remote = true;
        assert!(
            gallery.url().is_none(),
            "a remote path must never open a local file URL"
        );
    }
    #[test]
    fn a_suspended_attachment_returns_pixels_and_rejects_an_older_read() {
        let bytes = png();
        let budget = Budget::new(bytes.len(), 4);
        let Loaded::Ready(pixels) = bounded_handle(bytes.clone(), &budget) else {
            panic!("the fixture fits the pixel budget");
        };
        let attachment = chat::Attachment::file("/fixture/picture.png");
        let mut gallery = Gallery::attachment(None, attachment.clone(), pixels);
        assert_eq!(budget.pixels.available_permits(), 0);
        gallery.suspend();
        assert_eq!(budget.pixels.available_permits(), 4);
        assert!(
            matches!(&gallery.reload, Some(ViewerSource::Attachment(source)) if source == &attachment)
        );
        assert_eq!(gallery.position(), (1, 1));

        let (resume, _) = gallery.awaiting();
        assert!(
            !gallery.resume(resume, false),
            "the pane hid before the reply"
        );
        let (next_resume, _) = gallery.awaiting();
        assert_ne!(resume, next_resume);
        assert!(!gallery.resume(resume, true));
        assert!(gallery.resume(next_resume, true));
        drop(gallery.read(ViewerHost::Dialog));
        let (previous_read, id) = gallery.awaiting();

        gallery.suspend();
        let (resume, _) = gallery.awaiting();
        assert!(gallery.resume(resume, true));
        drop(gallery.read(ViewerHost::Dialog));
        assert_ne!(gallery.awaiting().0, previous_read);
        gallery.loaded(previous_read, &id, bounded_handle(bytes.clone(), &budget));
        assert!(gallery.selected_image(ViewerHost::Dialog).is_none());
        assert_eq!(budget.pixels.available_permits(), 4);
        let (serial, id) = gallery.awaiting();
        gallery.loaded(serial, &id, bounded_handle(bytes, &budget));
        assert!(gallery.selected_image(ViewerHost::Dialog).is_some());
    }

    #[test]
    fn a_figure_viewer_reloads_its_file_after_suspension() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("figure.png");
        let bytes = png();
        std::fs::write(&path, &bytes).unwrap();
        let budget = Budget::new(bytes.len(), 4);
        let Loaded::Ready(handle) = bounded_handle(bytes, &budget) else {
            panic!("the fixture fits the pixel budget");
        };
        let origin = Origin {
            root: directory.path().to_owned(),
            child: false,
            device: None,
        };
        let mut gallery = Gallery::figure(None, path, origin, handle);
        assert_eq!(budget.pixels.available_permits(), 0);
        gallery.suspend();
        assert_eq!(budget.pixels.available_permits(), 4);
        let (resume, _) = gallery.awaiting();
        assert!(gallery.resume(resume, true));
        drop(gallery.read(ViewerHost::Dialog));
        let (serial, id) = gallery.awaiting();
        let result = gallery.reload.as_ref().unwrap().read();
        gallery.loaded(serial, &id, result);
        assert_eq!(
            pixel_size(gallery.entries[0].shown().unwrap()),
            Some((1, 1))
        );
    }

    #[test]
    fn the_viewer_keeps_only_the_shown_pictures_whole_read() {
        let pixels = || iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
        let entry = |id: &str| Entry {
            id: id.into(),
            row: None,
            managed: false,
            path: format!("/fixture/{id}.png"),
            label: id.into(),
            preview: Some(pixels()),
            full: None,
            error: None,
            source: Some(Arc::new(chat::Item {
                id: id.into(),
                role: chat::Role::Assistant,
                content: ItemContent::Image {
                    path: format!("/fixture/{id}.png"),
                    description: String::new(),
                    reference: None,
                },
                started_at: None,
                at: None,
            })),
        };
        let mut gallery = Gallery {
            entries: vec![entry("a"), entry("b")],
            selected: 0,
            remote: false,
            reset: 0,
            geometry: Default::default(),
            transcript: None,
            from_transcript: false,
            origin: Some(Origin {
                root: "/fixture".into(),
                child: false,
                device: None,
            }),
            serial: 0,
            reading: None,
            reload: None,
            suspended: false,
        };
        // A read the viewer has moved on from, or one for an earlier viewer,
        // is not kept.
        drop(gallery.read(ViewerHost::Dialog));
        let (serial, first) = gallery.awaiting();
        gallery.loaded(serial, "b", Loaded::Ready(pixels()));
        gallery.loaded(serial + 1, &first, Loaded::Ready(pixels()));
        assert!(gallery.entries.iter().all(|entry| entry.full.is_none()));
        gallery.loaded(serial, &first, Loaded::Failed("gone".into()));
        assert_eq!(gallery.entries[0].error.as_deref(), Some("gone"));
        // Browsing away and back tries a failed picture again.
        drop(gallery.next(ViewerHost::Dialog, true));
        drop(gallery.next(ViewerHost::Dialog, false));
        assert_eq!(gallery.entries[0].error, None);
        gallery.loaded(serial, &first, Loaded::Ready(pixels()));
        assert!(gallery.entries[0].full.is_none());
        let (current, shown) = gallery.awaiting();
        gallery.loaded(current, &shown, Loaded::Ready(pixels()));
        assert!(gallery.entries[0].full.is_some());
        // Only the shown picture is held whole.
        drop(gallery.next(ViewerHost::Dialog, true));
        assert!(gallery.entries[0].full.is_none());
    }
}
