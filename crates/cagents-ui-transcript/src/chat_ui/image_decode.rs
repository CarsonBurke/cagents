//! Decoding transcript and attachment images within the process's image
//! memory budget: encoded bytes, decoder working sets and retained pixels each
//! take their permits before the work that needs them.
use cagents::chat;
use cosmic::iced;
use std::path::Path;
use std::sync::Arc;

mod decode;
use decode::Undecodable;

// Keep the pixel lease in the decoded buffer itself: cached turns, galleries,
// detached widget trees and renderer host buffers all clone it. Counting cache
// entries alone would release their budget while those clones still exist.
const MAX_PIXELS: u64 = 64 * 1024 * 1024;
const MAX_SIDE: u32 = 32_768;
const ENCODED_BUDGET: usize = 64 * 1024 * 1024;
// Retained RGBA buffers share this budget, including renderer host clones. GPU
// atlas allocations follow iced's separate lifecycle. Decoder-internal scratch
// obeys its best-effort limit; this does not cap total process/renderer memory.
// Sized to 256 MiB so a single full-size 64 MP RGBA8 image (256 MiB) can always
// be admitted without deadlocking a waiting gallery read, while thumbnails still
// reserve only their tiny downscaled footprint.
const PIXEL_BUDGET: usize = 256 * 1024 * 1024;
pub const DECODE_BUDGET: usize = 512 * 1024 * 1024;
const MAX_DECODE_BYTES: u64 = DECODE_BUDGET as u64;

/// Semaphores for encoded bytes, decoder working sets and retained pixels.
pub struct Budget {
    encoded: Arc<tokio::sync::Semaphore>,
    pixels: Arc<tokio::sync::Semaphore>,
    decode: Arc<tokio::sync::Semaphore>,
    /// Told whenever retained pixels are given back.
    given_back: Arc<tokio::sync::watch::Sender<()>>,
}
impl Budget {
    pub fn new(encoded: usize, pixels: usize) -> Self {
        Self {
            encoded: Arc::new(tokio::sync::Semaphore::new(encoded)),
            pixels: Arc::new(tokio::sync::Semaphore::new(pixels)),
            decode: Arc::new(tokio::sync::Semaphore::new(DECODE_BUDGET)),
            given_back: Arc::new(tokio::sync::watch::Sender::new(())),
        }
    }
    /// Takes `bytes` of retained pixels, or says what a read waits for.
    fn retain(&self, bytes: u32) -> Result<Retained, Loaded> {
        // Heard from before the attempt, so memory given back right after it
        // isn't missed.
        let given_back = self.given_back.subscribe();
        match self.pixels.clone().try_acquire_many_owned(bytes) {
            Ok(permit) => Ok(Retained {
                permit,
                given_back: GivenBack(self.given_back.clone()),
            }),
            Err(_) => Err(Loaded::Deferred(Pressure {
                resource: self.pixels.clone(),
                permits: bytes,
                given_back: Some(given_back),
            })),
        }
    }
    /// Waits for `bytes` of transient decoding memory, such as encoding a
    /// decoded image needs, inside an image worker. It fails only once the
    /// budget's semaphore is closed, which it never is in practice.
    pub fn admit_transient(&self, bytes: u32) -> Result<tokio::sync::OwnedSemaphorePermit, Loaded> {
        DecodeAdmission::Wait.reserve(&self.decode, bytes)
    }
    /// How many bytes of retained pixels are free.
    #[cfg(any(test, feature = "test-support"))]
    pub fn available_pixels(&self) -> usize {
        self.pixels.available_permits()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn block_decoder(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.decode
            .clone()
            .try_acquire_many_owned(DECODE_BUDGET as u32)
            .unwrap()
    }
}
/// The process's image budget, which every transcript image shares.
pub fn budget() -> &'static Budget {
    static BUDGET: std::sync::OnceLock<Budget> = std::sync::OnceLock::new();
    BUDGET.get_or_init(|| Budget::new(ENCODED_BUDGET, PIXEL_BUDGET))
}
struct Pixels {
    bytes: Box<[u8]>,
    _retained: Retained,
}
/// Memory for retained pixels. Its fields drop in order, so those who wait
/// hear of it once it is free.
struct Retained {
    permit: tokio::sync::OwnedSemaphorePermit,
    given_back: GivenBack,
}
impl Retained {
    /// Gives `excess` bytes back.
    fn shrink(&mut self, excess: usize) {
        if excess > 0 {
            drop(self.permit.split(excess));
            self.given_back.tell();
        }
    }
}
struct GivenBack(Arc<tokio::sync::watch::Sender<()>>);
impl GivenBack {
    fn tell(&self) {
        self.0.send_replace(());
    }
}
impl Drop for GivenBack {
    fn drop(&mut self) {
        self.tell();
    }
}
/// The exact resource that prevented admission. Waiting does not occupy an
/// image worker, and only real permit release (including last widget/gallery
/// owners) can satisfy it. Semaphore admission remains the memory authority.
///
/// A wait for retained pixels takes none until all it needs are free. Queued
/// at the semaphore, a large picture would be handed every byte given back
/// until it had enough, and keep it from smaller ones that already fit.
#[derive(Clone)]
pub struct Pressure {
    resource: Arc<tokio::sync::Semaphore>,
    permits: u32,
    /// Hears of retained pixels given back since the read was deferred; none
    /// for transient decoding work.
    given_back: Option<tokio::sync::watch::Receiver<()>>,
}
impl Pressure {
    /// How much more of the budget the deferred read needs than is free now.
    pub fn missing(&self) -> usize {
        (self.permits as usize).saturating_sub(self.resource.available_permits())
    }
    /// Whether the deferred read waits on retained pixels, rather than on
    /// transient decoding work.
    pub fn retained(&self) -> bool {
        self.given_back.is_some()
    }
    /// Waits until the memory is free.
    pub async fn available(&self) {
        let Some(mut given_back) = self.given_back.clone() else {
            let permit = self.resource.clone().acquire_many_owned(self.permits).await;
            drop(permit);
            return;
        };
        while self.missing() > 0 {
            some_given_back(&mut given_back).await;
        }
    }
    /// Waits as [`Self::available`] does, but only until some retained pixels
    /// are given back. If more are still missing then, the wait is returned,
    /// so that they can be looked for: another read may have taken those
    /// meant for this one.
    pub async fn freed(mut self) -> Result<(), Self> {
        let Some(given_back) = &mut self.given_back else {
            self.available().await;
            return Ok(());
        };
        if self.resource.available_permits() < self.permits as usize {
            some_given_back(given_back).await;
        }
        if self.missing() == 0 {
            Ok(())
        } else {
            Err(self)
        }
    }
}
async fn some_given_back(given_back: &mut tokio::sync::watch::Receiver<()>) {
    if given_back.changed().await.is_err() {
        // The budget and all its pixels are gone: nothing is left to free.
        std::future::pending::<()>().await;
    }
}
impl PartialEq for Pressure {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.resource, &other.resource)
            && self.permits == other.permits
            && self.retained() == other.retained()
    }
}
impl Eq for Pressure {}
impl std::hash::Hash for Pressure {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.resource).hash(state);
        self.permits.hash(state);
        self.retained().hash(state);
    }
}
#[cfg(any(test, feature = "test-support"))]
impl Pressure {
    pub fn for_test(resource: Arc<tokio::sync::Semaphore>, permits: u32) -> Self {
        Self {
            resource,
            permits,
            given_back: None,
        }
    }

    /// A read deferred for `permits` bytes of pixels, none of them free.
    pub fn on_pixels(permits: u32) -> Self {
        Self {
            resource: Arc::new(tokio::sync::Semaphore::new(0)),
            permits,
            given_back: Some(tokio::sync::watch::Sender::new(()).subscribe()),
        }
    }
}
fn reserve(
    resource: &Arc<tokio::sync::Semaphore>,
    permits: u32,
) -> Result<tokio::sync::OwnedSemaphorePermit, Loaded> {
    resource
        .clone()
        .try_acquire_many_owned(permits)
        .map_err(|_| {
            Loaded::Deferred(Pressure {
                resource: resource.clone(),
                permits,
                given_back: None,
            })
        })
}
impl AsRef<[u8]> for Pixels {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}
/// The outcome of reading an image within the budget.
#[derive(Clone)]
pub enum Loaded {
    Ready(iced::widget::image::Handle),
    Unavailable,
    Failed(String),
    Deferred(Pressure),
}
pub fn bounded_handle(bytes: Vec<u8>, budget: &Budget) -> Loaded {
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

/// How a read takes the budget's permits: `Defer` returns
/// [`Loaded::Deferred`] at once when memory is short, for previews read
/// outside a worker that retry later; `Wait` blocks until it is free, for a
/// caller that already holds an image worker and needs the whole image.
#[derive(Clone, Copy)]
pub enum DecodeAdmission {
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
            Self::Defer => reserve(resource, bytes),
            Self::Wait => {
                iced::futures::executor::block_on(resource.clone().acquire_many_owned(bytes))
                    .map_err(|_| Loaded::Unavailable)
            }
        }
    }
}

/// Decodes `bytes` into an RGBA handle no larger than `bound`, with its
/// encoded bytes, decoder working set and retained pixels admitted by
/// `budget`.
pub fn decode_handle(
    bytes: &[u8],
    budget: &Budget,
    bound: Option<(u32, u32)>,
    max_bytes: usize,
    admission: DecodeAdmission,
) -> Loaded {
    decode_within(bytes, budget, bound, max_bytes, admission).unwrap_or(Loaded::Unavailable)
}

/// [`decode_handle`], telling an image that can't be decoded from one past
/// the limits.
fn decode_within(
    bytes: &[u8],
    budget: &Budget,
    bound: Option<(u32, u32)>,
    max_bytes: usize,
    admission: DecodeAdmission,
) -> Result<Loaded, Undecodable> {
    if bytes.len() > max_bytes {
        return Ok(Loaded::Unavailable);
    }
    let _encoded = match admission.reserve(&budget.encoded, bytes.len() as u32) {
        Ok(permit) => permit,
        Err(loaded) => return Ok(loaded),
    };
    // A codec may allocate before revealing its dimensions. Admit its full
    // working set up front so two decoders cannot both hold metadata while
    // waiting to reserve more memory. Previews retry outside the worker.
    let _decode = match admission.reserve(&budget.decode, DECODE_BUDGET as u32) {
        Ok(permit) => permit,
        Err(loaded) => return Ok(loaded),
    };
    use image::ImageDecoder;
    let (mut decoder, orientation) = decode::decoder(bytes)?;
    let (width, height) = decoder.dimensions();
    let pixel_count = u64::from(width) * u64::from(height);
    decode::check_size(width, height)?;
    if decoder.total_bytes() > MAX_DECODE_BYTES {
        return Err(Undecodable::TooLarge);
    }
    // Codec work and decoded pixels fit in the transient reservation. The
    // decoder is gone before conversion, rotation and thumbnailing, which
    // can each use up to one more full-size RGBA buffer.
    let retained_pixels = bound.map_or(pixel_count, |(bound_width, bound_height)| {
        pixel_count.min(u64::from(bound_width) * u64::from(bound_height))
    });
    let mut retained = match budget.retain((retained_pixels * 4) as u32) {
        Ok(retained) => retained,
        Err(deferred) => return Ok(deferred),
    };
    let orientation = orientation.unwrap_or_else(|| {
        decoder
            .orientation()
            .unwrap_or(image::metadata::Orientation::NoTransforms)
    });
    let Ok(decoded) = image::DynamicImage::from_decoder(decoder) else {
        return Ok(Loaded::Unavailable);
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
    let Some(excess) = retained.permit.num_permits().checked_sub(rgba.len()) else {
        return Ok(Loaded::Unavailable);
    };
    // Renderer clones retain exactly the actual thumbnail allocation, rather
    // than its conservative square admission reservation.
    retained.shrink(excess);
    let bytes = iced::advanced::graphics::core::Bytes::from_owner(Pixels {
        bytes: rgba.into_raw().into_boxed_slice(),
        _retained: retained,
    });
    Ok(Loaded::Ready(iced::widget::image::Handle::from_rgba(
        width, height, bytes,
    )))
}
pub fn read_file(path: impl AsRef<Path>) -> Option<Vec<u8>> {
    let file = crate::file_read::Reader::open_nonblocking(path.as_ref()).ok()?;
    if !file.info.regular || file.info.bytes > chat::MAX_INLINE_IMAGE_BYTES as u64 {
        return None;
    }
    let bytes = file
        .read_up_to(chat::MAX_INLINE_IMAGE_BYTES as u64 + 1)
        .ok()?;
    (bytes.len() <= chat::MAX_INLINE_IMAGE_BYTES).then_some(bytes)
}

/// Why [`validate_attachment`] turned an image down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unattachable {
    /// Decoding memory was taken, and trying again later may succeed.
    Busy,
    /// An image of this type with more pixels than this app decodes. Its
    /// file may be fine, for an agent to open with its own tools.
    TooLarge(image::ImageFormat),
    /// No image the store keeps, and why.
    Refused(&'static str),
}

impl std::fmt::Display for Unattachable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Busy => "Image memory is busy. Try attaching the image again.",
            Self::TooLarge(_) => "The image exceeds the image dimensions limit.",
            Self::Refused(reason) => reason,
        })
    }
}

/// Fully decode before publishing durable bytes, with the existing global
/// admission limits. Only a 1-pixel temporary preview is retained and dropped.
/// The image store's own size bound is the only one: a provider is sent an
/// image larger than it takes inline by its path.
pub fn validate_attachment(bytes: &[u8]) -> Result<image::ImageFormat, Unattachable> {
    if bytes.is_empty() || bytes.len() as u64 > chat::attachment_assets::MAX_IMAGE_BYTES {
        return Err(Unattachable::Refused(
            "Image exceeds the 32 MiB image size limit.",
        ));
    }
    let format = image::guess_format(bytes)
        .map_err(|_| Unattachable::Refused("The file is not a supported image."))?;
    if !matches!(
        format,
        image::ImageFormat::Png
            | image::ImageFormat::Jpeg
            | image::ImageFormat::Gif
            | image::ImageFormat::WebP
    ) {
        return Err(Unattachable::Refused(
            "The file is not a supported attachment image.",
        ));
    }
    match decode_within(
        bytes,
        budget(),
        Some((1, 1)),
        chat::attachment_assets::MAX_IMAGE_BYTES as usize,
        DecodeAdmission::Wait,
    ) {
        Ok(Loaded::Ready(_)) => Ok(format),
        Ok(Loaded::Deferred(_)) => Err(Unattachable::Busy),
        Err(Undecodable::TooLarge) => Err(Unattachable::TooLarge(format)),
        Ok(Loaded::Unavailable | Loaded::Failed(_)) | Err(Undecodable::Damaged) => {
            Err(Unattachable::Refused("The image is damaged."))
        }
    }
}

/// The image at `path`, no larger than `bound`.
pub fn thumbnail(path: &Path, bound: (u32, u32)) -> Loaded {
    thumbnail_with_budget(path, budget(), bound)
}

fn thumbnail_with_budget(path: &Path, budget: &Budget, bound: (u32, u32)) -> Loaded {
    read_file(path).map_or(Loaded::Unavailable, |bytes| {
        bounded_handle_within(bytes, budget, Some(bound))
    })
}

#[cfg(any(test, feature = "test-support"))]
pub fn bytes_handle(bytes: Vec<u8>) -> Option<iced::widget::image::Handle> {
    match bounded_handle(bytes, &Budget::new(ENCODED_BUDGET, PIXEL_BUDGET)) {
        Loaded::Ready(handle) => Some(handle),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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

    /// A large picture that waits holds no memory it can't use yet, so one
    /// that fits what is free is read although it came later.
    #[test]
    fn a_waiting_picture_keeps_no_memory_from_one_that_fits() {
        use iced::futures::FutureExt;
        let budget = Budget::new(1024, 12);
        let read = |width: u32| {
            let mut bytes = Vec::new();
            image::write_buffer_with_format(
                &mut std::io::Cursor::new(&mut bytes),
                &vec![7; width as usize * 4],
                width,
                1,
                image::ExtendedColorType::Rgba8,
                image::ImageFormat::Png,
            )
            .unwrap();
            bounded_handle(bytes, &budget)
        };
        let shown = read(2);
        assert!(matches!(shown, Loaded::Ready(_)));
        let Loaded::Deferred(large) = read(3) else {
            panic!("only a third of what it needs is free");
        };
        let mut available = Box::pin(large.available());
        assert!((&mut available).now_or_never().is_none());
        let mut freed = Box::pin(large.clone().freed());
        assert!((&mut freed).now_or_never().is_none());

        let small = read(1);
        assert!(matches!(small, Loaded::Ready(_)));
        drop(small);
        assert!((&mut available).now_or_never().is_none());
        let Some(Err(large)) = (&mut freed).now_or_never() else {
            panic!("it hears that some was given back, and that it lacks more");
        };
        assert_eq!(large.missing(), 8);
        drop(shown);
        assert!((&mut available).now_or_never().is_some());
        assert!(matches!(large.freed().now_or_never(), Some(Ok(()))));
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
        let task = std::thread::spawn(move || sender.send(thumbnail(&fifo, (128, 128))).unwrap());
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
            thumbnail_with_budget(&path, &budget, (128, 128)),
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
                    0 => {
                        assert!(matches!(loaded, Loaded::Deferred(pressure) if pressure.retained()))
                    }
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
        // 8192 × 8193 RGBA8 IHDR (just over 64 MP) and its CRC. The pinned
        // decoder can read the header without reading any of the pixel data.
        bytes[16..33].copy_from_slice(&[
            0, 0, 32, 0, 0, 0, 32, 1, 8, 6, 0, 0, 0, 0xb9, 0xf6, 0x19, 0xfc,
        ]);
        assert_eq!(
            image::ImageReader::with_format(std::io::Cursor::new(&bytes), image::ImageFormat::Png)
                .into_dimensions()
                .unwrap(),
            (8192, 8193)
        );
        assert!(matches!(
            decode::decoder(&bytes),
            Err(Undecodable::TooLarge)
        ));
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
            assert!(decode::decoder(&bytes).is_err());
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
    fn tall_full_page_screenshots_and_high_res_headers_decode_within_budget() {
        // 1440 × 6000 full-page screenshot (8.64 MP -> 34.56 MiB RGBA8)
        let mut bytes = Vec::new();
        image::write_buffer_with_format(
            &mut std::io::Cursor::new(&mut bytes),
            &vec![42u8; 1440 * 6000 * 4],
            1440,
            6000,
            image::ExtendedColorType::Rgba8,
            image::ImageFormat::Png,
        )
        .unwrap();
        let budget = Budget::new(ENCODED_BUDGET, PIXEL_BUDGET);
        let Loaded::Ready(iced::widget::image::Handle::Rgba { width, height, .. }) =
            bounded_handle(bytes.clone(), &budget)
        else {
            panic!("1440x6000 full-page screenshot must decode cleanly in chat pipeline")
        };
        assert_eq!((width, height), (1440, 6000));

        // Thumbnail admission stays tiny even for a tall full-page screenshot.
        let small_budget = Budget::new(bytes.len(), 128 * 128 * 4);
        assert!(matches!(
            bounded_handle_size(bytes, &small_budget, Some(128)),
            Loaded::Ready(_)
        ));

        // Over-16MP (e.g. 24 MP 6000×4000) fits under the 64 MP ceiling, while
        // >MAX_SIDE (32769×1) and >64 MP (8192×8193) are rejected.
        assert!(decode::fits(6000, 4000));
        assert!(decode::fits(1440, 12000));
        assert!(!decode::fits(MAX_SIDE + 1, 1));
        assert!(!decode::fits(1, MAX_SIDE + 1));
        assert!(!decode::fits(8192, 8193));
    }
}
