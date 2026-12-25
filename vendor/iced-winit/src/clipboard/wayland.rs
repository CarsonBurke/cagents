//! Use the same Wayland connection for selection reads, writes and DnD.

use std::{borrow::Cow, io, sync::Arc};

use clipboard_wayland::{DndSender, RectangleWrapper};
use dnd::{DataWrapper, DndAction, DndDestinationRectangle, DndSurface, Icon};
use smithay_clipboard::{
    mime::{AllowedMimeTypes, MimeType},
    text::Text,
};
use window_clipboard::mime::{self, ClipboardData};
use winit::{
    raw_window_handle::{HasDisplayHandle, RawDisplayHandle},
    window::Window,
};

use super::{
    ControlSender, Kind, ReadResult, WriteError, WriteResult, report_error,
};

pub(super) struct Clipboard(smithay_clipboard::Clipboard<DndSurface>);

impl Clipboard {
    pub(super) fn connect(
        window: &dyn Window,
        sender: &ControlSender,
    ) -> Option<Self> {
        let RawDisplayHandle::Wayland(handle) =
            window.display_handle().ok()?.as_raw()
        else {
            return None;
        };
        // The owning Clipboard drops this connection before its Arc<Window>.
        #[allow(unsafe_code)]
        let clipboard = unsafe {
            smithay_clipboard::Clipboard::new(handle.display.as_ptr())
        };
        let _ =
            clipboard.init_dnd(Box::new(DndSender(Arc::new(sender.clone()))));
        Some(Self(clipboard))
    }

    pub(super) fn read_text(
        &self,
        kind: Kind,
        reply: impl FnOnce(ReadResult<String>) + Send + 'static,
    ) {
        self.0.load_mime_async(
            kind == Kind::Primary,
            Text::allowed(),
            move |result| {
                let text = result.and_then(|data| {
                    Text::try_from(data).map(|text| text.0).map_err(|_| {
                        io::Error::from(io::ErrorKind::InvalidData)
                    })
                });
                reply(selection_result(text));
            },
        );
    }

    pub(super) fn read_data(
        &self,
        kind: Kind,
        mimes: Vec<String>,
        reply: impl FnOnce(ReadResult<(Vec<u8>, String)>) + Send + 'static,
    ) {
        let allowed = mimes
            .into_iter()
            .map(|mime| MimeType::from(Cow::Owned(mime)))
            .collect::<Vec<_>>();
        self.0
            .load_mime_async(kind == Kind::Primary, allowed, move |result| {
                reply(selection_result(
                    result.map(|(data, mime)| (data, mime.to_string())),
                ));
            });
    }

    pub(super) fn write(&self, kind: Kind, contents: String) {
        match kind {
            Kind::Standard => self.0.store_text(contents),
            Kind::Primary => self.0.store_primary_text(contents),
        }
    }

    pub(super) fn write_data<
        D: smithay_clipboard::mime::AsMimeTypes + Send + 'static,
    >(
        &self,
        kind: Kind,
        contents: D,
    ) {
        match kind {
            Kind::Standard => self.0.store(contents),
            Kind::Primary => self.0.store_primary(contents),
        }
    }

    pub(super) fn write_result(
        &self,
        contents: String,
        reply: impl FnOnce(WriteResult) + Send + 'static,
    ) {
        self.write_data_result(Text(contents), reply);
    }

    pub(super) fn write_data_result<
        D: smithay_clipboard::mime::AsMimeTypes + Send + 'static,
    >(
        &self,
        contents: D,
        reply: impl FnOnce(WriteResult) + Send + 'static,
    ) {
        self.0.store_async(contents, move |result| {
            reply(result.map_err(|error| {
                if error.kind() == io::ErrorKind::NotConnected {
                    return WriteError::Unfocused;
                }
                log::warn!("Could not write to the clipboard: {error}");
                WriteError::Refused
            }));
        });
    }

    pub(super) fn start_dnd<D: mime::AsMimeTypes + Send + 'static>(
        &self,
        internal: bool,
        source: DndSurface,
        icon: Option<Icon>,
        contents: D,
        actions: DndAction,
    ) {
        self.0.start_dnd(
            internal,
            source,
            icon.map(Into::into),
            DataWrapper(contents),
            actions.into(),
        );
    }

    pub(super) fn end_dnd(&self) {
        self.0.end_dnd();
    }

    pub(super) fn register_dnd_destination(
        &self,
        surface: DndSurface,
        rectangles: Vec<DndDestinationRectangle>,
    ) {
        self.0.register_dnd_destination(
            surface,
            rectangles
                .into_iter()
                .map(|rectangle| RectangleWrapper(rectangle).into())
                .collect(),
        );
    }

    pub(super) fn set_action(&self, action: DndAction) {
        self.0.set_action(action.into());
    }

    pub(super) fn peek_offer(
        &self,
        mime: Cow<'static, str>,
    ) -> io::Result<ClipboardData> {
        self.0
            .peek_offer::<DataWrapper<ClipboardData>>(Some(MimeType::from(
                mime,
            )))
            .map(|data| data.0)
    }
}

fn selection_result<T>(result: io::Result<T>) -> ReadResult<T> {
    match result {
        // Nothing to read, or a window without the keyboard, which the
        // compositor offers nothing.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotConnected
            ) =>
        {
            Ok(None)
        }
        result => report_error(result.map(Some)),
    }
}
