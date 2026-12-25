//! Access the clipboard.

#[cfg(all(
    feature = "x11",
    unix,
    not(any(
        target_family = "wasm",
        target_os = "redox",
        target_os = "android",
        target_vendor = "apple"
    ))
))]
mod x11;

#[cfg(wayland_platform)]
mod wayland;

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{any::Any, borrow::Cow, cell::Cell};

use crate::Control;

use crate::core::clipboard::{DndSource, DynIconSurface};
use crate::core::clipboard::{
    Kind, ReadError, ReadResult, WriteError, WriteResult,
};
use crate::core::window;
use log::trace;
use std::sync::Arc;
use winit::dpi::LogicalSize;
use winit::window::{Window, WindowId};

use dnd::{DndAction, DndDestinationRectangle, DndSurface, Icon};
use window_clipboard::{
    dnd::DndProvider,
    mime::{self, ClipboardData, ClipboardStoreData},
};

thread_local! {
    static WIDGET_WRITE_OBSERVER: Cell<Option<fn()>> = const { Cell::new(None) };
}

/// Observes writes to the standard clipboard made directly by widgets on
/// this UI thread. Clipboard tasks and primary selection writes are separate.
pub fn set_widget_clipboard_write_observer(observer: Option<fn()>) {
    WIDGET_WRITE_OBSERVER.set(observer);
}

fn notify_widget_write(kind: Kind) {
    if kind == Kind::Standard
        && let Some(observer) = WIDGET_WRITE_OBSERVER.get()
    {
        observer();
    }
}

/// A buffer for short-term storage and transfer within and between
/// applications.
pub struct Clipboard {
    state: State,
    read_window: Option<window::Id>,
    native_reads: Arc<AtomicUsize>,
    pub(crate) requested_logical_size: Arc<Mutex<Option<LogicalSize<f32>>>>,
}

pub(crate) struct StartDnd {
    pub(crate) internal: bool,
    pub(crate) source_surface: Option<DndSource>,
    pub(crate) icon_surface: Option<DynIconSurface>,
    pub(crate) content: Box<dyn mime::AsMimeTypes + Send + 'static>,
    pub(crate) actions: DndAction,
}

enum State {
    Connected {
        clipboard: Backend,
        sender: ControlSender,
        // Held until drop to satisfy the safety invariants of
        // `window_clipboard::Clipboard`.
        //
        // Note that the field ordering is load-bearing.
        #[allow(dead_code)]
        window: Arc<dyn Window>,
        queued_events: Vec<StartDnd>,
        #[cfg(all(
            feature = "x11",
            unix,
            not(any(
                target_family = "wasm",
                target_os = "redox",
                target_os = "android",
                target_vendor = "apple"
            ))
        ))]
        x11_reader: Option<x11::Reader>,
    },
    Unavailable,
}

enum Backend {
    Native(window_clipboard::Clipboard),
    #[cfg(wayland_platform)]
    Wayland(wayland::Clipboard),
}

impl Backend {
    fn connect(window: &dyn Window, _sender: &ControlSender) -> Option<Self> {
        #[cfg(wayland_platform)]
        if let Some(clipboard) = wayland::Clipboard::connect(window, _sender) {
            return Some(Self::Wayland(clipboard));
        }
        // The owning Clipboard drops this connection before its Arc<Window>.
        #[allow(unsafe_code)]
        unsafe { window_clipboard::Clipboard::connect(window) }
            .ok()
            .map(Self::Native)
    }

    fn write(
        &mut self,
        kind: Kind,
        contents: String,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match self {
            Self::Native(clipboard) => match kind {
                Kind::Standard => clipboard.write(contents),
                Kind::Primary => {
                    clipboard.write_primary(contents).unwrap_or(Ok(()))
                }
            },
            #[cfg(wayland_platform)]
            Self::Wayland(clipboard) => {
                clipboard.write(kind, contents);
                Ok(())
            }
        }
    }

    fn write_data<D: mime::AsMimeTypes + Send + Sync + 'static>(
        &mut self,
        kind: Kind,
        contents: ClipboardStoreData<D>,
    ) {
        match self {
            Self::Native(clipboard) => {
                let _ = match kind {
                    Kind::Standard => clipboard.write_data(contents),
                    Kind::Primary => clipboard.write_primary_data(contents),
                };
            }
            #[cfg(wayland_platform)]
            Self::Wayland(clipboard) => clipboard.write_data(kind, contents),
        }
    }

    fn write_result(
        &mut self,
        contents: String,
        reply: impl FnOnce(WriteResult) + Send + 'static,
    ) {
        match self {
            Self::Native(clipboard) => {
                reply(native_write_result(Some(clipboard.write(contents))));
            }
            #[cfg(wayland_platform)]
            Self::Wayland(clipboard) => clipboard.write_result(contents, reply),
        }
    }

    fn write_data_result<D: mime::AsMimeTypes + Send + Sync + 'static>(
        &mut self,
        contents: ClipboardStoreData<D>,
        reply: impl FnOnce(WriteResult) + Send + 'static,
    ) {
        match self {
            Self::Native(clipboard) => {
                reply(native_write_result(clipboard.write_data(contents)));
            }
            #[cfg(wayland_platform)]
            Self::Wayland(clipboard) => {
                clipboard.write_data_result(contents, reply);
            }
        }
    }

    fn start_dnd<D: mime::AsMimeTypes + Send + 'static>(
        &self,
        internal: bool,
        source: DndSurface,
        icon: Option<Icon>,
        contents: D,
        actions: DndAction,
    ) {
        match self {
            Self::Native(clipboard) => {
                clipboard.start_dnd(internal, source, icon, contents, actions)
            }
            #[cfg(wayland_platform)]
            Self::Wayland(clipboard) => {
                clipboard.start_dnd(internal, source, icon, contents, actions)
            }
        }
    }

    fn end_dnd(&self) {
        match self {
            Self::Native(clipboard) => clipboard.end_dnd(),
            #[cfg(wayland_platform)]
            Self::Wayland(clipboard) => clipboard.end_dnd(),
        }
    }

    fn register_dnd_destination(
        &self,
        surface: DndSurface,
        rectangles: Vec<DndDestinationRectangle>,
    ) {
        match self {
            Self::Native(clipboard) => {
                clipboard.register_dnd_destination(surface, rectangles)
            }
            #[cfg(wayland_platform)]
            Self::Wayland(clipboard) => {
                clipboard.register_dnd_destination(surface, rectangles)
            }
        }
    }

    fn set_action(&self, action: DndAction) {
        match self {
            Self::Native(clipboard) => clipboard.set_action(action),
            #[cfg(wayland_platform)]
            Self::Wayland(clipboard) => clipboard.set_action(action),
        }
    }

    fn peek_offer(
        &self,
        mime: Cow<'static, str>,
    ) -> std::io::Result<ClipboardData> {
        match self {
            Self::Native(clipboard) => clipboard.peek_offer(Some(mime)),
            #[cfg(wayland_platform)]
            Self::Wayland(clipboard) => clipboard.peek_offer(mime),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ControlSender {
    pub(crate) sender:
        iced_futures::futures::channel::mpsc::UnboundedSender<crate::Control>,
    pub(crate) proxy: winit::event_loop::EventLoopProxy,
}

impl dnd::Sender<DndSurface> for ControlSender {
    fn send(
        &self,
        event: dnd::DndEvent<DndSurface>,
    ) -> Result<(), std::sync::mpsc::SendError<dnd::DndEvent<DndSurface>>> {
        let res =
            self.sender
                .unbounded_send(Control::Dnd(event))
                .map_err(|_err| {
                    std::sync::mpsc::SendError(dnd::DndEvent::Offer(
                        None,
                        dnd::OfferEvent::Leave,
                    ))
                });
        self.proxy.wake_up();
        res
    }
}

fn report_error<T>(
    result: Result<Option<T>, impl std::fmt::Display>,
) -> ReadResult<T> {
    result.map_err(|error| {
        log::warn!("Could not read the clipboard: {error}");
        ReadError
    })
}

/// `None` is a backend that can't hold this kind of contents.
fn native_write_result(
    result: Option<Result<(), Box<dyn std::error::Error>>>,
) -> WriteResult {
    match result {
        Some(Ok(())) => Ok(()),
        Some(Err(error)) => {
            log::warn!("Could not write to the clipboard: {error}");
            Err(WriteError::Refused)
        }
        None => Err(WriteError::Refused),
    }
}

fn read_reply<T>(
    sender: ControlSender,
    window: Option<window::Id>,
    reply: impl FnOnce(ReadResult<T>) + Send + 'static,
) -> impl FnOnce(ReadResult<T>) + Send + 'static {
    move |result| {
        let failed = result.is_err();
        reply(result);

        if window.is_some() || failed {
            let _ =
                sender
                    .sender
                    .unbounded_send(Control::ClipboardReadCompleted {
                        window,
                        failed,
                    });
            sender.proxy.wake_up();
        }
    }
}

// Wayland uses its existing clipboard worker. For the synchronous backends,
// cap the number of short-lived worker threads. Each owns its read connection.
const MAX_NATIVE_READS: usize = 4;

fn spawn_read<T: Send + 'static>(
    active: &Arc<AtomicUsize>,
    reply: impl FnOnce(ReadResult<T>) + Send + 'static,
    read: impl FnOnce() -> ReadResult<T> + Send + 'static,
) {
    if active
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            (count < MAX_NATIVE_READS).then_some(count + 1)
        })
        .is_err()
    {
        reply(Err(ReadError));
        return;
    }

    struct Read<T, Reply: FnOnce(ReadResult<T>)> {
        active: Arc<AtomicUsize>,
        reply: Option<Reply>,
        result: ReadResult<T>,
    }

    impl<T, Reply: FnOnce(ReadResult<T>)> Drop for Read<T, Reply> {
        fn drop(&mut self) {
            self.active.fetch_sub(1, Ordering::Relaxed);
            if let Some(reply) = self.reply.take() {
                reply(std::mem::replace(&mut self.result, Err(ReadError)));
            }
        }
    }

    let mut request = Read {
        active: Arc::clone(active),
        reply: Some(reply),
        result: Err(ReadError),
    };
    // Dropping the request also replies if thread creation or the read fails.
    if let Err(error) = std::thread::Builder::new()
        .name("iced-clipboard".into())
        .spawn(move || {
            request.result = read();
            drop(request);
        })
    {
        log::warn!("Could not start the clipboard reader: {error}");
    }
}

fn with_native_clipboard<T>(
    window: &dyn Window,
    read: impl FnOnce(&window_clipboard::Clipboard) -> Option<T>,
) -> ReadResult<T> {
    let connect_and_read = || {
        // The read's worker owns the window until after the clipboard drops.
        #[allow(unsafe_code)]
        let clipboard = unsafe { window_clipboard::Clipboard::connect(window) };
        report_error(clipboard.map(|clipboard| read(&clipboard)))
    };

    #[cfg(target_os = "macos")]
    return objc::rc::autoreleasepool(connect_and_read);
    #[cfg(not(target_os = "macos"))]
    connect_and_read()
}

impl Clipboard {
    /// Creates a new [`Clipboard`] for the given window.
    pub(crate) fn connect(
        window: Arc<dyn Window>,
        sender: ControlSender,
    ) -> Clipboard {
        #[cfg(all(
            feature = "x11",
            unix,
            not(any(
                target_family = "wasm",
                target_os = "redox",
                target_os = "android",
                target_vendor = "apple"
            ))
        ))]
        let x11_reader = x11::Reader::for_window(window.as_ref());

        let state = Backend::connect(window.as_ref(), &sender)
            .map(|clipboard| State::Connected {
                clipboard,
                sender,
                window,
                queued_events: Vec::new(),
                #[cfg(all(
                    feature = "x11",
                    unix,
                    not(any(
                        target_family = "wasm",
                        target_os = "redox",
                        target_os = "android",
                        target_vendor = "apple"
                    ))
                ))]
                x11_reader,
            })
            .unwrap_or(State::Unavailable);

        Clipboard {
            state,
            read_window: None,
            native_reads: Arc::default(),
            requested_logical_size: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn proxy(&self) -> Option<winit::event_loop::EventLoopProxy> {
        if let State::Connected {
            sender: ControlSender { proxy, .. },
            ..
        } = &self.state
        {
            Some(proxy.clone())
        } else {
            None
        }
    }

    /// Creates a new [`Clipboard`] that isn't associated with a window.
    /// This clipboard will never contain a copied value.
    pub fn unconnected() -> Clipboard {
        Clipboard {
            state: State::Unavailable,
            read_window: None,
            native_reads: Arc::default(),
            requested_logical_size: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn get_queued(&mut self) -> Vec<StartDnd> {
        match &mut self.state {
            State::Connected { queued_events, .. } => {
                std::mem::take(queued_events)
            }
            State::Unavailable => {
                log::error!("Invalid request for queued dnd events");
                Vec::<StartDnd>::new()
            }
        }
    }

    pub(crate) fn set_read_window(&mut self, id: window::Id) {
        self.read_window = Some(id);
    }

    /// Requests clipboard text without waiting for a selection owner.
    pub(crate) fn read_text(
        &self,
        kind: Kind,
        window: Option<window::Id>,
        reply: impl FnOnce(ReadResult<String>) + Send + 'static,
    ) {
        let State::Connected {
            clipboard,
            sender,
            window: owner,
            ..
        } = &self.state
        else {
            reply(Ok(None));
            return;
        };
        let reply = read_reply(sender.clone(), window, reply);

        #[cfg(wayland_platform)]
        if let Backend::Wayland(clipboard) = clipboard {
            clipboard.read_text(kind, reply);
            return;
        }
        #[cfg(not(wayland_platform))]
        let _ = clipboard;

        #[cfg(all(
            feature = "x11",
            unix,
            not(any(
                target_family = "wasm",
                target_os = "redox",
                target_os = "android",
                target_vendor = "apple"
            ))
        ))]
        if let State::Connected {
            x11_reader: Some(reader),
            ..
        } = &self.state
        {
            let reader = reader.clone();
            spawn_read(&self.native_reads, reply, move || {
                report_error(reader.read_text(kind))
            });
            return;
        }

        let owner = Arc::clone(owner);
        spawn_read(&self.native_reads, reply, move || {
            with_native_clipboard(owner.as_ref(), |clipboard| match kind {
                Kind::Standard => clipboard.read().ok(),
                Kind::Primary => clipboard.read_primary().and_then(Result::ok),
            })
        });
    }

    /// Writes the given text contents to the [`Clipboard`].
    pub fn write(&mut self, kind: Kind, contents: String) {
        match &mut self.state {
            State::Connected { clipboard, .. } => {
                let result = clipboard.write(kind, contents);

                match result {
                    Ok(()) => {}
                    Err(error) => {
                        log::warn!("error writing to clipboard: {error}");
                    }
                }
            }
            State::Unavailable => {}
        }
    }

    /// Writes text to the standard clipboard and reports the outcome.
    pub(crate) fn write_result(
        &mut self,
        contents: String,
        reply: impl FnOnce(WriteResult) + Send + 'static,
    ) {
        match &mut self.state {
            State::Connected { clipboard, .. } => {
                clipboard.write_result(contents, reply);
            }
            State::Unavailable => reply(Err(WriteError::Refused)),
        }
    }

    /// Returns the identifier of the window used to create the [`Clipboard`], if any.
    pub fn window_id(&self) -> Option<WindowId> {
        match &self.state {
            State::Connected { window, .. } => Some(window.id()),
            State::Unavailable => None,
        }
    }

    pub(crate) fn read_data(
        &self,
        kind: Kind,
        mimes: Vec<String>,
        reply: impl FnOnce(ReadResult<(Vec<u8>, String)>) + Send + 'static,
    ) {
        let State::Connected {
            clipboard,
            sender,
            window,
            ..
        } = &self.state
        else {
            reply(Ok(None));
            return;
        };
        let reply = read_reply(sender.clone(), None, reply);

        #[cfg(wayland_platform)]
        if let Backend::Wayland(clipboard) = clipboard {
            clipboard.read_data(kind, mimes, reply);
            return;
        }
        #[cfg(not(wayland_platform))]
        let _ = clipboard;

        // The pinned window_clipboard backend has no raw X11 reader.
        #[cfg(all(
            feature = "x11",
            unix,
            not(any(
                target_family = "wasm",
                target_os = "redox",
                target_os = "android",
                target_vendor = "apple"
            ))
        ))]
        if let State::Connected {
            x11_reader: Some(reader),
            ..
        } = &self.state
        {
            let reader = reader.clone();
            spawn_read(&self.native_reads, reply, move || {
                report_error(reader.read(kind, &mimes))
            });
            return;
        }

        let window = Arc::clone(window);
        spawn_read(&self.native_reads, reply, move || {
            with_native_clipboard(window.as_ref(), |clipboard| match kind {
                Kind::Standard => {
                    clipboard.read_raw(mimes).and_then(Result::ok)
                }
                Kind::Primary => {
                    clipboard.read_primary_raw(mimes).and_then(Result::ok)
                }
            })
        });
    }

    pub fn write_data(
        &mut self,
        kind: Kind,
        contents: ClipboardStoreData<
            Box<dyn Send + Sync + 'static + mime::AsMimeTypes>,
        >,
    ) {
        if let State::Connected { clipboard, .. } = &mut self.state {
            clipboard.write_data(kind, contents);
        }
    }

    /// Writes MIME data to the standard clipboard and reports the outcome.
    pub(crate) fn write_data_result(
        &mut self,
        contents: ClipboardStoreData<
            Box<dyn Send + Sync + 'static + mime::AsMimeTypes>,
        >,
        reply: impl FnOnce(WriteResult) + Send + 'static,
    ) {
        match &mut self.state {
            State::Connected { clipboard, .. } => {
                clipboard.write_data_result(contents, reply);
            }
            State::Unavailable => reply(Err(WriteError::Refused)),
        }
    }

    pub fn start_dnd(
        &mut self,
        internal: bool,
        source_surface: Option<DndSource>,
        icon_surface: Option<DynIconSurface>,
        content: Box<dyn mime::AsMimeTypes + Send + 'static>,
        actions: DndAction,
    ) {
        match &mut self.state {
            State::Connected {
                queued_events,
                sender,
                ..
            } => {
                log::debug!(
                    "clipboard::start_dnd queued internal={} source={:?}",
                    internal,
                    source_surface
                );
                _ = sender.sender.unbounded_send(crate::Control::StartDnd);
                queued_events.push(StartDnd {
                    internal,
                    source_surface,
                    icon_surface,
                    content,
                    actions,
                });
            }
            State::Unavailable => {}
        }
    }

    pub fn register_dnd_destination(
        &self,
        surface: DndSurface,
        rectangles: Vec<DndDestinationRectangle>,
    ) {
        match &self.state {
            State::Connected { clipboard, .. } => {
                trace!(
                    target: "iced::winit::clipboard",
                    "register destination surface={:?} count={}",
                    surface,
                    rectangles.len()
                );
                for rect in &rectangles {
                    trace!(
                        target: "iced::winit::clipboard",
                        "rect id={:?} bounds=({:.2},{:.2},{:.2},{:.2}) actions={:?} preferred={:?}",
                        rect.id,
                        rect.rectangle.x,
                        rect.rectangle.y,
                        rect.rectangle.width,
                        rect.rectangle.height,
                        rect.actions,
                        rect.preferred
                    );
                }
                _ = clipboard.register_dnd_destination(surface, rectangles)
            }
            State::Unavailable => {}
        }
    }

    pub fn end_dnd(&self) {
        match &self.state {
            State::Connected { clipboard, .. } => _ = clipboard.end_dnd(),
            State::Unavailable => {}
        }
    }

    pub fn peek_dnd(&self, mime: String) -> Option<(Vec<u8>, String)> {
        match &self.state {
            State::Connected { clipboard, .. } => clipboard
                .peek_offer(Cow::Owned(mime))
                .ok()
                .map(|res| (res.0, res.1)),
            State::Unavailable => None,
        }
    }

    pub fn set_action(&self, action: DndAction) {
        match &self.state {
            State::Connected { clipboard, .. } => {
                _ = clipboard.set_action(action)
            }
            State::Unavailable => {}
        }
    }

    pub fn request_logical_window_size(&self, width: f32, height: f32) {
        let mut logical_size = self.requested_logical_size.lock().unwrap();
        *logical_size = Some(LogicalSize::new(width, height));
    }

    pub(crate) fn start_dnd_winit(
        &self,
        internal: bool,
        source_surface: DndSurface,
        icon_surface: Option<Icon>,
        content: Box<dyn mime::AsMimeTypes + Send + 'static>,
        actions: DndAction,
    ) {
        match &self.state {
            State::Connected { clipboard, .. } => {
                _ = clipboard.start_dnd(
                    internal,
                    source_surface,
                    icon_surface,
                    content,
                    actions,
                )
            }
            State::Unavailable => {}
        }
    }
}

impl crate::core::Clipboard for Clipboard {
    fn read_text(
        &self,
        kind: Kind,
        reply: Box<dyn FnOnce(Option<String>) + Send>,
    ) {
        self.read_text(kind, self.read_window, move |result| {
            reply(result.unwrap_or_default());
        });
    }

    fn write(&mut self, kind: Kind, contents: String) {
        notify_widget_write(kind);
        Clipboard::write(self, kind, contents);
    }

    fn write_data(
        &mut self,
        kind: Kind,
        contents: ClipboardStoreData<
            Box<dyn Send + Sync + 'static + mime::AsMimeTypes>,
        >,
    ) {
        notify_widget_write(kind);
        Clipboard::write_data(self, kind, contents);
    }

    fn start_dnd(
        &mut self,
        internal: bool,
        source_surface: Option<DndSource>,
        icon_surface: Option<DynIconSurface>,
        content: Box<dyn mime::AsMimeTypes + Send + 'static>,
        actions: DndAction,
    ) {
        match &mut self.state {
            State::Connected {
                queued_events,
                sender,
                ..
            } => {
                log::debug!(
                    "clipboard::start_dnd queued internal={} source={:?}",
                    internal,
                    source_surface
                );
                _ = sender.sender.unbounded_send(Control::StartDnd);

                queued_events.push(StartDnd {
                    internal,
                    source_surface,
                    icon_surface,
                    content,
                    actions,
                });
            }
            State::Unavailable => {}
        }
    }

    fn register_dnd_destination(
        &self,
        surface: DndSurface,
        rectangles: Vec<DndDestinationRectangle>,
    ) {
        match &self.state {
            State::Connected { clipboard, .. } => {
                trace!(
                    target: "iced::winit::clipboard",
                    "register destination surface={:?} count={}",
                    surface,
                    rectangles.len()
                );
                for rect in &rectangles {
                    trace!(
                        target: "iced::winit::clipboard",
                        "rect id={:?} bounds=({:.2},{:.2},{:.2},{:.2}) actions={:?} preferred={:?}",
                        rect.id,
                        rect.rectangle.x,
                        rect.rectangle.y,
                        rect.rectangle.width,
                        rect.rectangle.height,
                        rect.actions,
                        rect.preferred
                    );
                }
                _ = clipboard.register_dnd_destination(surface, rectangles)
            }
            State::Unavailable => {}
        }
    }

    fn end_dnd(&self) {
        match &self.state {
            State::Connected { clipboard, .. } => _ = clipboard.end_dnd(),
            State::Unavailable => {}
        }
    }

    fn peek_dnd(&self, mime: String) -> Option<(Vec<u8>, String)> {
        match &self.state {
            State::Connected { clipboard, .. } => clipboard
                .peek_offer(Cow::Owned(mime))
                .ok()
                .map(|res| (res.0, res.1)),
            State::Unavailable => None,
        }
    }

    fn set_action(&self, action: DndAction) {
        match &self.state {
            State::Connected { clipboard, .. } => {
                _ = clipboard.set_action(action)
            }
            State::Unavailable => {}
        }
    }

    fn request_logical_window_size(&self, width: f32, height: f32) {
        let mut logical_size = self.requested_logical_size.lock().unwrap();
        *logical_size = Some(LogicalSize::new(width, height));
    }
}
