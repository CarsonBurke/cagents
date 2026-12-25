//! Access the clipboard.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use dnd::{DndAction, DndDestinationRectangle, DndSurface};
use mime::{self, AllowedMimeTypes, AsMimeTypes, ClipboardStoreData};

use crate::{Element, Vector, widget::tree::State, window};

#[derive(Debug)]
pub struct IconSurface<E> {
    pub element: E,
    pub state: State,
    pub offset: Vector,
}

pub type DynIconSurface = IconSurface<Box<dyn Any>>;

impl<T: 'static, R: 'static> IconSurface<Element<'static, (), T, R>> {
    pub fn new(
        element: Element<'static, (), T, R>,
        state: State,
        offset: Vector,
    ) -> Self {
        Self {
            element,
            state,
            offset,
        }
    }

    fn upcast(self) -> DynIconSurface {
        IconSurface {
            element: Box::new(self.element),
            state: self.state,
            offset: self.offset,
        }
    }
}

impl DynIconSurface {
    /// Downcast `element` to concrete type `Element<(), T, R>`
    ///
    /// Panics if type doesn't match
    pub fn downcast<T: 'static, R: 'static>(
        self,
    ) -> IconSurface<Element<'static, (), T, R>> {
        IconSurface {
            element: *self
                .element
                .downcast()
                .expect("drag-and-drop icon surface has invalid element type"),
            state: self.state,
            offset: self.offset,
        }
    }
}

/// A buffer for short-term storage and transfer within and between
/// applications.
pub trait Clipboard {
    /// Requests clipboard text. The window is redrawn when the read completes.
    fn read_text(
        &self,
        kind: Kind,
        reply: Box<dyn FnOnce(Option<String>) + Send>,
    );

    /// Writes the given text contents to the [`Clipboard`].
    fn write(&mut self, kind: Kind, contents: String);

    /// Writes the given contents to the [`Clipboard`].
    fn write_data(
        &mut self,
        _kind: Kind,
        _contents: ClipboardStoreData<
            Box<dyn Send + Sync + 'static + mime::AsMimeTypes>,
        >,
    ) {
    }

    /// Starts a DnD operation.
    fn register_dnd_destination(
        &self,
        _surface: DndSurface,
        _rectangles: Vec<DndDestinationRectangle>,
    ) {
    }

    /// Set the final action for the DnD operation.
    /// Only should be done if it is requested.
    fn set_action(&self, _action: DndAction) {}

    /// Registers Dnd destinations
    fn start_dnd(
        &mut self,
        _internal: bool,
        _source_surface: Option<DndSource>,
        _icon_surface: Option<DynIconSurface>,
        _content: Box<dyn AsMimeTypes + Send + 'static>,
        _actions: DndAction,
    ) {
    }

    /// Ends a DnD operation.
    fn end_dnd(&self) {}

    /// Consider using [`peek_dnd`] instead
    /// Peeks the data on the DnD with a specific mime type.
    /// Will return an error if there is no ongoing DnD operation.
    fn peek_dnd(&self, _mime: String) -> Option<(Vec<u8>, String)> {
        None
    }

    /// Request window size
    fn request_logical_window_size(&self, _width: f32, _height: f32) {}
}

/// The kind of [`Clipboard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The standard clipboard.
    Standard,
    /// The primary clipboard.
    ///
    /// Normally only present in X11 and Wayland.
    Primary,
}

/// A clipboard transfer failed. An absent selection or representation is
/// reported separately as a successful read with no contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadError;

impl ReadError {
    /// User-facing summary of an unsuccessful transfer.
    pub const MESSAGE: &'static str = "Couldn't read the clipboard";
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(Self::MESSAGE)
    }
}

impl std::error::Error for ReadError {}

/// Result of a clipboard read.
pub type ReadResult<T> = Result<Option<T>, ReadError>;

/// Why the system clipboard didn't take what was written to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteError {
    /// The application didn't have the keyboard focus that Wayland requires.
    Unfocused,
    /// The clipboard is missing, failed, or can't hold this kind of contents.
    Refused,
}

/// Result of a clipboard write.
pub type WriteResult = Result<(), WriteError>;

/// Text reads waiting to be applied by a widget in request order.
#[derive(Debug, Default)]
pub struct PendingText(VecDeque<(Kind, Receiver<Option<String>>)>);

impl Clone for PendingText {
    fn clone(&self) -> Self {
        // A copy of widget state never inherits the original's paste requests.
        Self::default()
    }
}

impl PendingText {
    /// Begin a read for this widget.
    pub fn request(&mut self, clipboard: &dyn Clipboard, kind: Kind) {
        // Keep key repeats bounded even if their replies arrive before an
        // earlier read. The queue owns the completed payloads until delivery.
        const MAX_PENDING: usize = 4;
        if self.0.len() == MAX_PENDING {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.0.push_back((kind, receiver));
        clipboard.read_text(
            kind,
            Box::new(move |text| {
                let _ = sender.send(text);
            }),
        );
    }

    /// Take completed reads up to the first outstanding request.
    pub fn drain_ready(&mut self) -> impl Iterator<Item = String> + '_ {
        self.drain_replies().filter_map(|(_, text)| text)
    }

    /// Take completed reads up to the first outstanding request, including
    /// those that found no text, each with the clipboard it read. A widget
    /// that can paste something other than text learns this way that the
    /// clipboard holds none.
    pub fn drain_replies(
        &mut self,
    ) -> impl Iterator<Item = (Kind, Option<String>)> + '_ {
        std::iter::from_fn(|| {
            let (kind, receiver) = self.0.front()?;
            let kind = *kind;
            let result = receiver.try_recv();
            if result == Err(TryRecvError::Empty) {
                return None;
            }
            self.0.pop_front();
            // A dropped sender is a read that never answered: no text.
            Some((kind, result.ok().flatten()))
        })
    }

    /// Returns whether all queued reads have been consumed or discarded.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Discard outstanding reads when the target changes.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// Starts a DnD operation.
/// icon surface is a tuple of the icon element and optionally the icon element state.
pub fn start_dnd<T: 'static, R: 'static>(
    clipboard: &mut dyn Clipboard,
    internal: bool,
    source_surface: Option<DndSource>,
    icon_surface: Option<IconSurface<Element<'static, (), T, R>>>,
    content: Box<dyn AsMimeTypes + Send + 'static>,
    actions: DndAction,
) {
    clipboard.start_dnd(
        internal,
        source_surface,
        icon_surface.map(IconSurface::upcast),
        content,
        actions,
    );
}

/// A null implementation of the [`Clipboard`] trait.
#[derive(Debug, Clone, Copy)]
pub struct Null;

impl Clipboard for Null {
    fn read_text(
        &self,
        _kind: Kind,
        reply: Box<dyn FnOnce(Option<String>) + Send>,
    ) {
        reply(None);
    }

    fn write(&mut self, _kind: Kind, _contents: String) {}
}

/// Reads the current content of the primary [`Clipboard`].
pub fn peek_dnd<T: AllowedMimeTypes>(
    clipboard: &mut dyn Clipboard,
    mime: Option<String>,
) -> Option<T> {
    let mime = mime.or_else(|| T::allowed().first().cloned())?;
    clipboard
        .peek_dnd(mime)
        .and_then(|data| T::try_from(data).ok())
}

/// Source of a DnD operation.
#[derive(Debug, Clone)]
pub enum DndSource {
    /// A widget is the source of the DnD operation.
    Widget(crate::id::Id),
    /// A surface is the source of the DnD operation.
    Surface(window::Id),
}

/// A list of DnD destination rectangles.
#[derive(Debug, Clone, Default)]
pub struct DndDestinationRectangles {
    /// The rectangle of the DnD destination.
    rectangles: Vec<DndDestinationRectangle>,
}

impl DndDestinationRectangles {
    /// Creates a new [`DndDestinationRectangles`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new [`DndDestinationRectangles`] with the given capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            rectangles: Vec::with_capacity(capacity),
        }
    }

    /// Pushes a new rectangle to the list of DnD destination rectangles.
    pub fn push(&mut self, rectangle: DndDestinationRectangle) {
        log::debug!(
            "clipboard: register dnd rectangle id={} rect=({}, {}, {}, {}) mimes={:?} actions={:?}",
            rectangle.id,
            rectangle.rectangle.x,
            rectangle.rectangle.y,
            rectangle.rectangle.width,
            rectangle.rectangle.height,
            rectangle.mime_types,
            rectangle.actions
        );
        self.rectangles.push(rectangle);
    }

    /// Appends the list of DnD destination rectangles to the current list.
    pub fn append(&mut self, other: &mut Vec<DndDestinationRectangle>) {
        self.rectangles.append(other);
    }

    /// Returns DnD destination rectangles in their original registration order.
    /// This consumes the [`DndDestinationRectangles`].
    ///
    /// Internal wrappers may translate, clip, scale or append this list without
    /// changing target priority. Native registration reverses it only once.
    pub fn into_rectangles(self) -> Vec<DndDestinationRectangle> {
        self.rectangles
    }

    /// Returns the final native list with the last registered target first.
    pub fn into_native_rectangles(mut self) -> Vec<DndDestinationRectangle> {
        self.rectangles.reverse();
        self.rectangles
    }
}

impl AsRef<[DndDestinationRectangle]> for DndDestinationRectangles {
    fn as_ref(&self) -> &[DndDestinationRectangle] {
        &self.rectangles
    }
}
