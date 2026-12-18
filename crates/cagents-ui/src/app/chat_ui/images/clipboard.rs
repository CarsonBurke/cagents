//! Image actions shared by transcript previews and the image viewer: the
//! context menu, the viewer's Copy control and Ctrl+C. A file pane's image
//! is copied here too, so every Copy image reports and supersedes alike.
//!
//! An action names the exact decoded handle the reader acted on, never an
//! item ID, so a preview replaced or re-decoded in the meantime cannot copy or
//! open pixels that were not clicked (#1563). A transcript preview is decoded
//! only as large as it is drawn, so Copy reads the whole of the picture that
//! preview shows again; pixels already whole are copied as they are. Either
//! way they are encoded (already oriented) as PNG on an image worker, and the
//! UI thread only hands the encoded bytes to the clipboard.
use super::*;
use cagents_ui_kit::image_surface::TiledImage;
use iced::advanced::image::Id;
use iced::clipboard::mime::AsMimeTypes;
use iced::widget::image::Handle;

const PNG: &str = "image/png";

/// Which displayed image an action refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageRef {
    /// A transcript preview of the conversation `Target` shows.
    Transcript(Target, Id),
    /// An entry of the image viewer open in `ViewerHost`.
    Viewer(ViewerHost, Id),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageCommand {
    Open,
    Copy,
    CopyPath,
    OpenExternally,
}

/// What an [`ImageRef`] currently resolves to.
pub(in crate::app) struct Resolved {
    /// The transcript item, for a preview that opens the viewer.
    pub(in crate::app) item: Option<String>,
    pub(in crate::app) handle: Handle,
    /// Where the whole picture is read from, when `handle` is a preview of
    /// it rather than every pixel.
    pub(in crate::app) source: Option<(Arc<chat::Item>, Origin)>,
    /// A literal file path the reader may copy; never a managed asset hint.
    pub(in crate::app) path: Option<String>,
    /// Where Open in another app sends it.
    pub(in crate::app) external: Option<External>,
}

/// Encoded PNG offered to the clipboard, shared rather than copied as it moves
/// through messages. Each paste request receives its own copy on the clipboard
/// worker thread.
#[derive(Clone)]
pub struct Png(std::sync::Arc<[u8]>);

impl AsMimeTypes for Png {
    fn available(&self) -> Cow<'static, [String]> {
        Cow::Owned(vec![PNG.to_owned()])
    }

    fn as_bytes(&self, mime_type: &str) -> Option<Cow<'static, [u8]>> {
        (mime_type == PNG).then(|| Cow::Owned(self.0.to_vec()))
    }
}

/// The pinned X11 clipboard backend accepts only text and silently drops
/// image data, so do not claim a copy there. An unknown backend (tests,
/// before the first window) is treated as capable.
pub(in crate::app) fn supported() -> bool {
    use cosmic::app::cosmic::WindowingSystem;
    !matches!(
        cosmic::app::cosmic::windowing_system(),
        Some(WindowingSystem::Xlib | WindowingSystem::Xcb)
    )
}

pub(in crate::app) const UNSUPPORTED: &str =
    "Copying image data needs a Wayland session: the X11 clipboard here accepts only text.";

fn encode(handle: &Handle) -> Result<Png, String> {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let Handle::Rgba {
        width,
        height,
        pixels,
        ..
    } = handle
    else {
        return Err("The image has no decoded pixels to copy.".into());
    };
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Adaptive)
        .write_image(pixels, *width, *height, image::ExtendedColorType::Rgba8)
        .map_err(|error| format!("Could not encode the image as PNG: {error}"))?;
    Ok(Png(png.into()))
}

/// A file pane's image as PNG, streamed a row at a time across its tiles so
/// a picture too large for one texture is never joined into a second copy of
/// its pixels.
fn encode_tiles(image: &TiledImage) -> Result<Png, String> {
    let failed = |error: png::EncodingError| format!("Could not encode the image as PNG: {error}");
    let incomplete = || Err("The image's decoded pixels are incomplete.".to_owned());
    let mut tiles: Vec<_> = image.tiles.iter().collect();
    tiles.sort_unstable_by_key(|tile| (tile.y, tile.x));
    // Bands of equally tall tiles, each as wide as the picture and starting
    // where the one above ends: anything else would cut the stream short or
    // run it over.
    let mut bands: Vec<(u32, Vec<(usize, &[u8])>)> = Vec::new();
    let (mut left, mut bottom) = (image.width, 0);
    for tile in tiles {
        let Handle::Rgba { pixels, .. } = &tile.handle else {
            return Err("The image has no decoded pixels to copy.".into());
        };
        let row = tile.width as usize * 4;
        if row == 0 || pixels.len() != row * tile.height as usize {
            return incomplete();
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
            _ => return incomplete(),
        }
    }
    if left != image.width || bottom != image.height {
        return incomplete();
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, image.width, image.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder.set_filter(png::Filter::Adaptive);
    let mut writer = encoder.write_header().map_err(failed)?;
    let mut stream = writer.stream_writer().map_err(failed)?;
    for (height, band) in &bands {
        for line in 0..*height as usize {
            for (row, pixels) in band {
                std::io::Write::write_all(&mut stream, &pixels[line * row..(line + 1) * row])
                    .map_err(|error| format!("Could not encode the image as PNG: {error}"))?;
            }
        }
    }
    stream.finish().map_err(failed)?;
    writer.finish().map_err(failed)?;
    Ok(Png(out.into()))
}

/// Encoder scratch and output are admitted against the decode budget at the
/// size of the raw pixels (fast PNG output rarely exceeds it), so concurrent
/// copies of large images wait for memory rather than adding to it.
fn encode_admission(handle: &Handle) -> u32 {
    match handle {
        Handle::Rgba { pixels, .. } => u32::try_from(pixels.len())
            .map_or(DECODE_BUDGET as u32, |bytes| {
                bytes.min(DECODE_BUDGET as u32)
            }),
        _ => 0,
    }
}

/// Start copying `handle`. A newer copy anywhere in the app supersedes this
/// one, including while it waits for memory or an image worker.
pub(in crate::app) fn copy(handle: Handle) -> Task<Message> {
    let intent = text_copy::Intent::begin();
    let current = intent.clone();
    cosmic::task::future(async move {
        let result = encode_admitted(handle, current).await;
        action(Action::ImageCopied(intent, result))
    })
}

/// Start copying the image a file pane shows. Its tiles together are every
/// pixel decoded from the file, so nothing is read again: a file on another
/// device is copied as it arrived, without another transfer.
fn copy_tiles(image: TiledImage) -> Task<Message> {
    let intent = text_copy::Intent::begin();
    let current = intent.clone();
    cosmic::task::future(async move {
        let result = run_worker(move || {
            if !current.is_current() {
                return Ok(None);
            }
            let bytes = u64::from(image.width) * u64::from(image.height) * 4;
            let _memory = budget()
                .admit_transient(bytes.min(DECODE_BUDGET as u64) as u32)
                .map_err(|_| "Image memory admission is closed.".to_owned())?;
            current
                .is_current()
                .then(|| encode_tiles(&image))
                .transpose()
        })
        .await
        .and_then(std::convert::identity);
        action(Action::ImageCopied(intent, result))
    })
}

/// Start copying the whole of the picture `item` shows, read again first.
fn copy_whole(item: Arc<chat::Item>, origin: Origin) -> Task<Message> {
    let intent = text_copy::Intent::begin();
    let current = intent.clone();
    cosmic::task::future(async move {
        let result =
            match run_worker(move || load(&item, &origin, Fit::Full, DecodeAdmission::Wait))
                .await
                .unwrap_or(Viewed::Loaded(Loaded::Unavailable))
            {
                Viewed::Unreadable(unreadable) => Err(unreadable.preview()),
                Viewed::Loaded(loaded) => match loaded {
                    Loaded::Ready(_) if !current.is_current() => Ok(None),
                    Loaded::Ready(handle) => encode_admitted(handle, current).await,
                    Loaded::Failed(error) => Err(error),
                    Loaded::Deferred(_) => Err(
                        "Image memory is busy. Close other images and copy this one again.".into(),
                    ),
                    Loaded::Unavailable => {
                        Err("The image could not be read again to copy it.".into())
                    }
                },
            };
        action(Action::ImageCopied(intent, result))
    })
}

/// `handle` as PNG, once memory for encoding it is admitted, unless a newer
/// copy has superseded this one by then.
async fn encode_admitted(
    handle: Handle,
    current: text_copy::Intent,
) -> Result<Option<Png>, String> {
    run_worker(move || {
        if !current.is_current() {
            return Ok(None);
        }
        let _memory = budget()
            .admit_transient(encode_admission(&handle))
            .map_err(|_| "Image memory admission is closed.".to_owned())?;
        current.is_current().then(|| encode(&handle)).transpose()
    })
    .await?
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MenuCommand(ImageRef, ImageCommand);

impl widget::menu::Action for MenuCommand {
    type Message = Message;

    fn message(&self) -> Message {
        action(Action::Image(self.0, self.1))
    }
}

/// One context menu entry: its label and command.
type MenuEntry = (&'static str, ImageCommand);

/// The image context menu's entries. `path` and `external` say whether those
/// actions apply to this image. Copy image is always offered: where the
/// clipboard cannot hold image data, choosing it says why, which a disabled
/// item cannot.
fn entries(image: ImageRef, path: bool, external: bool) -> Vec<MenuEntry> {
    let mut entries = Vec::with_capacity(4);
    if matches!(image, ImageRef::Transcript(..)) {
        entries.push(("Open image", ImageCommand::Open));
    }
    entries.push(("Copy image", ImageCommand::Copy));
    if path {
        entries.push(("Copy image path", ImageCommand::CopyPath));
    }
    if external {
        entries.push(("Open in another app", ImageCommand::OpenExternally));
    }
    entries
}

/// The image context menu. Ctrl+C is shown where it works: in the viewer.
pub(in crate::app) fn menu(
    image: ImageRef,
    path: bool,
    external: bool,
) -> Vec<widget::menu::Tree<Message>> {
    use widget::menu::{Item, KeyBind, key_bind::Modifier};
    let items = entries(image, path, external)
        .into_iter()
        .map(|(label, command)| Item::Button(label, None, MenuCommand(image, command)))
        .collect();
    let mut key_binds = HashMap::new();
    if matches!(image, ImageRef::Viewer(..)) {
        key_binds.insert(
            KeyBind {
                modifiers: vec![Modifier::Ctrl],
                key: iced::keyboard::Key::Character("c".into()),
            },
            MenuCommand(image, ImageCommand::Copy),
        );
    }
    widget::menu::items(&key_binds, items)
}

/// The file an image literally names: an absolute path, a `file://` URL, or a
/// path relative to the conversation's working directory. Managed assets are
/// excluded (their snapshot path is a non-authority hint), as are inline data,
/// other URLs, cached inline images, and a child's relative path, whose
/// working directory is unknown here.
fn literal_path(runtime: &Runtime, content: &ItemContent) -> Option<PathBuf> {
    let ItemContent::Image {
        path, reference, ..
    } = content
    else {
        return None;
    };
    if reference.is_some() || path.is_empty() || path.starts_with("data:") {
        return None;
    }
    if let Some(path) = local_file(path) {
        return Some(path);
    }
    // A relative path names a file in the conversation's worktree; a subagent
    // transcript's worktree is not the one the session launched in.
    (runtime.selected_subagent.is_none()
        && Path::new(path).is_relative()
        && !Url::parse(path).is_ok_and(|url| !url.scheme().is_empty()))
    .then(|| runtime.session.launch.recipe.working_directory.join(path))
}

/// The local file an absolute path or `file://` URL names, if it is one worth
/// offering. A provider's inline image decoded into the private transcript
/// cache is gone with the conversation, so only its pixels are worth copying.
pub(in crate::app) fn local_file(path: &str) -> Option<PathBuf> {
    let path = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        Url::parse(path)
            .ok()
            .filter(|url| url.scheme() == "file")?
            .to_file_path()
            .ok()?
    };
    (!crate::chat::is_cached_inline_image(&path)).then_some(path)
}

/// Whether a preview offers Copy image path; checked on every view.
pub(in crate::app) fn has_copyable_path(runtime: &Runtime, content: &ItemContent) -> bool {
    literal_path(runtime, content).is_some()
}

/// The image path Copy image path writes.
pub(in crate::app) fn copyable_path(runtime: &Runtime, content: &ItemContent) -> Option<String> {
    literal_path(runtime, content).map(|path| path.to_string_lossy().into_owned())
}

/// The transcript preview currently drawn with `image`, if it still is.
pub(in crate::app) fn resolve(runtime: &Runtime, image: Id) -> Option<Resolved> {
    let Some((id, handle, whole)) = runtime
        .presentation_cache()
        .iter()
        .find_map(|(id, cached)| {
            cached
                .image
                .as_ref()
                .filter(|handle| handle.id() == image)
                .map(|handle| (id, handle, cached.image_whole))
        })
    else {
        // An image an answer's Markdown shows.
        return runtime.figures.resolve(image);
    };
    let item = super::image_item(runtime, id)?;
    Some(Resolved {
        item: Some(id.clone()),
        handle: handle.clone(),
        // A preview reduced to its tile or column is copied whole.
        source: (!whole).then(|| (item.clone(), Origin::of(runtime))),
        path: copyable_path(runtime, &item.content),
        external: None,
    })
}

impl Cagents {
    /// Copy image in the file pane `card`, from its toolbar, its context
    /// menu or Ctrl+C.
    pub(in crate::app) fn copy_pane_image(&mut self, card: CardId) -> Task<Message> {
        let image = match self.cards.get(&card) {
            Some(CardRuntime::Repository(runtime)) => runtime.shown_image(),
            Some(CardRuntime::PullRequests(pane)) => pane.runtime.shown_image(),
            _ => None,
        };
        let Some(image) = image.cloned() else {
            return Task::none();
        };
        if !supported() {
            self.status = Some(TransientNotice::warning(UNSUPPORTED));
            return Task::none();
        }
        copy_tiles(image)
    }

    pub(in crate::app) fn image_command(
        &mut self,
        image: ImageRef,
        command: ImageCommand,
    ) -> Task<Message> {
        let resolved = match image {
            ImageRef::Viewer(host, id) => self
                .image_viewer(host)
                .and_then(|gallery| gallery.resolve(id)),
            ImageRef::Transcript(target, id) => self
                .chat_runtime_mut(target)
                .and_then(|runtime| resolve(runtime, id)),
        };
        let Some(resolved) = resolved else {
            self.status = Some(TransientNotice::warning(
                "That image is no longer shown. Open it again to use it.",
            ));
            return Task::none();
        };
        match command {
            ImageCommand::Open => match (image, resolved.item) {
                (ImageRef::Transcript(target, _), Some(item)) => {
                    let Some(row) = self.chat_runtime_mut(target).and_then(|runtime| {
                        let item = super::image_item(runtime, &item)?;
                        Some(runtime.row_target(item))
                    }) else {
                        return Task::none();
                    };
                    self.handle_chat_ui(Action::OpenImage(target, row))
                }
                _ => Task::none(),
            },
            ImageCommand::Copy if !supported() => {
                self.status = Some(TransientNotice::warning(UNSUPPORTED));
                Task::none()
            }
            ImageCommand::Copy => match resolved.source {
                Some((item, origin)) => copy_whole(item, origin),
                None => copy(resolved.handle),
            },
            ImageCommand::CopyPath => match resolved.path {
                Some(path) => {
                    text_copy::invalidate();
                    self.status = Some(TransientNotice::success("Copied image path"));
                    iced::clipboard::write(path).map(cosmic::Action::App)
                }
                None => Task::none(),
            },
            ImageCommand::OpenExternally => match resolved.external {
                Some(external) => self.open_image_externally(external),
                None => Task::none(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(png: &Png) -> image::RgbaImage {
        assert_eq!(png.available().as_ref(), [PNG]);
        let bytes = png.as_bytes(PNG).unwrap();
        assert!(png.as_bytes("text/plain").is_none());
        image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
            .unwrap()
            .into_rgba8()
    }

    #[test]
    fn copy_encodes_the_displayed_pixels_losslessly_as_png() {
        let pixels = vec![
            255, 0, 0, 255, 0, 255, 0, 128, //
            0, 0, 255, 0, 10, 20, 30, 255, //
            1, 2, 3, 4, 250, 251, 252, 253,
        ];
        let handle = Handle::from_rgba(2, 3, pixels.clone());
        let decoded = decode(&encode(&handle).unwrap());
        assert_eq!(decoded.dimensions(), (2, 3));
        assert_eq!(decoded.into_raw(), pixels, "alpha and colour survive");
    }

    /// A file pane's image larger than one texture is copied whole, its
    /// tiles streamed in place in whatever order they are kept.
    #[test]
    fn tiles_are_encoded_as_the_one_picture_they_cover() {
        use cagents_ui_kit::image_surface::TileHandle;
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

        let missing = image(vec![tile(0, 0, 3, 2), tile(3, 0, 2, 2), tile(0, 2, 3, 1)]);
        let error = encode_tiles(&missing).err().unwrap();
        assert!(error.contains("incomplete"), "{error}");
    }

    /// Ctrl+C over a file pane's image, and Copy image from its menus, copy
    /// the pixels the pane decoded; other chords stay the pane's.
    #[test]
    fn a_file_panes_image_is_copied_from_its_decoded_pixels() {
        use cagents_ui_kit::editor::{FileContent, ImageTile, LoadedFile};
        use iced::keyboard::{Event, Key, Location, Modifiers, key};
        let _context = text_copy::isolated_context();
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let (mut runtime, identity) = RepositoryRuntime::selection_fixture(card, "chart.png");
        let pixels = vec![10, 20, 30, 255, 40, 50, 60, 128];
        drop(runtime.update(RepositoryAction::FileLoaded {
            identity,
            result: Ok(LoadedFile {
                source: "chart.png".into(),
                content: FileContent::Image {
                    width: 2,
                    height: 1,
                    file_bytes: 70,
                    has_transparency: true,
                    tiles: vec![ImageTile {
                        x: 0,
                        y: 0,
                        width: 2,
                        height: 1,
                        rgba: pixels.clone().into(),
                    }],
                },
            }),
        }));
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        let press = |key: Key, modifiers: Modifiers, repeat: bool| Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: key::Physical::Code(key::Code::KeyC),
            location: Location::Standard,
            modifiers,
            text: None,
            repeat,
        };
        let copied = |task: Task<Message>| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    use iced::futures::StreamExt;
                    let mut stream = iced::runtime::task::into_stream(task).unwrap();
                    while let Some(action) = stream.next().await {
                        if let iced::runtime::Action::Output(cosmic::Action::App(
                            Message::ChatUi(Action::ImageCopied(_, Ok(Some(png)))),
                        )) = action
                        {
                            return png;
                        }
                    }
                    panic!("the copy reports PNG data");
                })
        };

        let ctrl_c = press(Key::Character("c".into()), Modifiers::CTRL, false);
        let (task, _) = app
            .pane_image_key(&ctrl_c, false)
            .expect("Ctrl+C over the image is the pane's copy");
        assert_eq!(decode(&copied(task)).into_raw(), pixels);
        let held = press(Key::Character("c".into()), Modifiers::CTRL, true);
        let (task, _) = app.pane_image_key(&held, false).unwrap();
        assert!(iced::runtime::task::into_stream(task).is_none(), "once");
        let plain = press(Key::Character("c".into()), Modifiers::empty(), false);
        assert!(app.pane_image_key(&plain, false).is_none());
        assert!(
            app.pane_image_key(&ctrl_c, true).is_none(),
            "a control took it"
        );

        let task = app.update(Message::Repository(RepositoryAction::CopyImage { card }));
        assert_eq!(decode(&copied(task)).into_raw(), pixels);
    }

    #[test]
    fn a_handle_without_decoded_pixels_is_refused() {
        let error = encode(&Handle::from_path("/no/pixels.png")).err().unwrap();
        assert!(error.contains("no decoded pixels"), "{error}");
    }

    #[test]
    fn a_large_image_is_encoded_by_an_image_worker_and_reported_back() {
        let _context = text_copy::isolated_context();
        // Large enough to exercise multi-megabyte buffers in an unoptimized test build.
        let (width, height) = (2048usize, 1024usize);
        let mut pixels = vec![0u8; width * height * 4];
        for (index, pixel) in pixels.chunks_exact_mut(4).enumerate() {
            pixel.copy_from_slice(&[(index % 251) as u8, (index / width) as u8, 7, 255]);
        }
        let handle = Handle::from_rgba(width as u32, height as u32, pixels);
        // Building the task does no encoding; the worker does it when polled.
        let task = copy(handle);
        let message = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                use iced::futures::StreamExt;
                let mut stream = iced::runtime::task::into_stream(task).unwrap();
                match stream.next().await {
                    Some(iced::runtime::Action::Output(message)) => message,
                    _ => panic!("the copy task reports its result"),
                }
            });
        let cosmic::Action::App(Message::ChatUi(Action::ImageCopied(intent, Ok(Some(png))))) =
            message
        else {
            panic!("a current copy produces PNG data");
        };
        assert!(intent.is_current());
        let decoded = decode(&png);
        assert_eq!(decoded.dimensions(), (2048, 1024));
        let last = width * height - 1;
        assert_eq!(
            decoded.get_pixel(2047, 1023).0,
            [(last % 251) as u8, (last / width) as u8, 7, 255]
        );
    }

    #[test]
    fn a_newer_copy_supersedes_an_encode_that_has_not_started() {
        let _context = text_copy::isolated_context();
        let task = copy(Handle::from_rgba(1, 1, vec![1, 2, 3, 255]));
        text_copy::invalidate();
        let message = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                use iced::futures::StreamExt;
                let mut stream = iced::runtime::task::into_stream(task).unwrap();
                match stream.next().await {
                    Some(iced::runtime::Action::Output(message)) => message,
                    _ => panic!("the copy task reports its result"),
                }
            });
        let cosmic::Action::App(Message::ChatUi(Action::ImageCopied(intent, Ok(None)))) = message
        else {
            panic!("a superseded copy encodes nothing");
        };
        assert!(!intent.is_current());
    }

    #[test]
    fn previews_and_the_viewer_offer_the_actions_that_apply() {
        use ImageCommand::*;
        use widget::menu::Action as _;
        let target = Target {
            card: CardId::new(),
            generation: 1,
        };
        let id = Handle::from_rgba(1, 1, vec![0; 4]).id();
        let preview = ImageRef::Transcript(target, id);
        let viewer = ImageRef::Viewer(ViewerHost::Pane(target), id);
        assert_eq!(
            entries(preview, true, false),
            [
                ("Open image", Open),
                ("Copy image", Copy),
                ("Copy image path", CopyPath),
            ]
        );
        assert_eq!(
            entries(viewer, false, true),
            [
                ("Copy image", Copy),
                ("Open in another app", OpenExternally)
            ]
        );
        // Each menu item sends its own command for the same exact image.
        for (_, command) in entries(viewer, true, true) {
            assert!(matches!(
                MenuCommand(viewer, command).message(),
                Message::ChatUi(Action::Image(image, sent)) if image == viewer && sent == command
            ));
        }
        assert_eq!(menu(viewer, true, true).len(), 3);
    }

    #[test]
    fn encoding_memory_is_admitted_at_the_raw_pixel_size() {
        assert_eq!(encode_admission(&Handle::from_rgba(3, 2, vec![0; 24])), 24);
        assert_eq!(encode_admission(&Handle::from_path("/no/pixels.png")), 0);
    }

    #[test]
    fn a_copy_superseded_after_queueing_cannot_write_image_data() {
        use iced::futures::StreamExt;
        use iced::runtime::{Action, clipboard};
        let _context = text_copy::isolated_context();
        let intent = text_copy::Intent::begin();
        let task: Task<Message> = intent.write_data(Png(vec![1, 2, 3].into()));
        let effect = iced::futures::executor::block_on(
            iced::runtime::task::into_stream(task).unwrap().next(),
        );
        text_copy::invalidate();
        let Some(Action::Clipboard(clipboard::Action::WriteDataIf { is_current, .. })) = effect
        else {
            panic!("the task must queue a guarded MIME clipboard action");
        };
        assert!(!is_current());
    }
}
