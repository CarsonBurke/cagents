//! Smithay Clipboard
//!
//! Provides access to the Wayland clipboard for gui applications. The user
//! should have surface around.

#![deny(clippy::all, clippy::if_not_else, clippy::enum_glob_use)]

// Keep this local patch fresh when worktrees share Cargo artifacts.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

use std::borrow::Cow;
use std::ffi::c_void;
use std::io::{Error, ErrorKind, Result};
use std::sync::atomic::AtomicUsize;
use std::sync::{mpsc, Arc};
use std::time::Instant;

use sctk::reexports::calloop::channel::{self, Sender};
use sctk::reexports::client::backend::Backend;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::Connection;

#[cfg(feature = "dnd")]
pub mod dnd;
pub mod mime;
mod read;
mod state;
pub mod text;
mod worker;

use mime::{AllowedMimeTypes, AsMimeTypes, MimeType};
use read::{ReadReply, READ_TIMEOUT};
use state::Target;
use text::Text;
use worker::StoreReply;

pub type SimpleClipboard = Clipboard<WlSurface>;

/// Access to a Wayland clipboard.
pub struct Clipboard<T> {
    request_sender: Sender<worker::Command<T>>,
    pending_reads: Arc<AtomicUsize>,
    clipboard_thread: Option<std::thread::JoinHandle<()>>,
    connection: Connection,
}

impl<T: 'static + Send + Clone> Clipboard<T> {
    /// Creates new clipboard which will be running on its own thread with its
    /// own event queue to handle clipboard requests.
    ///
    /// # Safety
    ///
    /// `display` must be a valid `*mut wl_display` pointer, and it must remain
    /// valid for as long as `Clipboard` object is alive.
    pub unsafe fn new(display: *mut c_void) -> Self {
        let backend = unsafe { Backend::from_foreign_display(display.cast()) };
        let connection = Connection::from_backend(backend);

        // Create channel to send data to clipboard thread.
        let (request_sender, rx_chan) = channel::channel();
        let name = String::from("smithay-clipboard");
        let clipboard_thread = worker::spawn(name, connection.clone(), rx_chan);

        Self { request_sender, pending_reads: Arc::default(), clipboard_thread, connection }
    }

    /// Load custom clipboard data.
    ///
    /// Load the requested type from a clipboard on the last observed seat.
    pub fn load<D: AllowedMimeTypes + 'static>(&self) -> Result<D> {
        self.load_inner(Target::Clipboard, D::allowed())
    }

    /// Load clipboard data.
    ///
    /// Loads content from a clipboard on a last observed seat.
    pub fn load_text(&self) -> Result<String> {
        self.load::<Text>().map(|t| t.0)
    }

    /// Load custom primary clipboard data.
    ///
    /// Load the requested type from a primary clipboard on the last observed
    /// seat.
    pub fn load_primary<D: AllowedMimeTypes + 'static>(&self) -> Result<D> {
        self.load_inner(Target::Primary, D::allowed())
    }

    /// Load primary clipboard data.
    ///
    /// Loads content from a  primary clipboard on a last observed seat.
    pub fn load_primary_text(&self) -> Result<String> {
        self.load_primary::<Text>().map(|t| t.0)
    }

    /// Load clipboard data for sepecific mime types.
    ///
    /// Loads content from a  primary clipboard on a last observed seat.
    pub fn load_mime<D: TryFrom<(Vec<u8>, MimeType)>>(
        &self,
        allowed: impl Into<Cow<'static, [MimeType]>>,
    ) -> Result<D> {
        self.load_inner(Target::Clipboard, allowed).and_then(|d| {
            D::try_from(d).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "Failed to load data of the requested type.",
                )
            })
        })
    }

    /// Load primary clipboard data for specific mime types.
    ///
    /// Loads content from a  primary clipboard on a last observed seat.
    pub fn load_primary_mime<D: TryFrom<(Vec<u8>, MimeType)>>(
        &self,
        allowed: impl Into<Cow<'static, [MimeType]>>,
    ) -> Result<D> {
        self.load_inner(Target::Primary, allowed).and_then(|d| {
            D::try_from(d).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "Failed to load data of the requested type.",
                )
            })
        })
    }

    /// Request data for the first matching MIME type without waiting for the
    /// selection owner.
    ///
    /// Set `primary` to read the primary selection instead of the clipboard.
    /// `reply` runs once, usually on the clipboard worker, and should
    /// return promptly.
    pub fn load_mime_async(
        &self,
        primary: bool,
        allowed: impl Into<Cow<'static, [MimeType]>>,
        reply: impl FnOnce(Result<(Vec<u8>, MimeType)>) + Send + 'static,
    ) {
        let target = if primary { Target::Primary } else { Target::Clipboard };
        self.request_load(target, allowed.into(), reply);
    }

    /// Store custom data to a clipboard.
    ///
    /// Stores data of the provided type to a clipboard on a last observed seat.
    pub fn store<D: AsMimeTypes + Send + 'static>(&self, data: D) {
        self.store_inner(data, Target::Clipboard, None);
    }

    /// Store custom data to a clipboard and report the outcome.
    ///
    /// `reply` runs on the clipboard worker once it has asked the compositor
    /// to set the selection, or could not, and should return promptly.
    /// `ErrorKind::NotConnected` means that this client doesn't have the
    /// keyboard focus that setting a selection requires.
    pub fn store_async<D: AsMimeTypes + Send + 'static>(
        &self,
        data: D,
        reply: impl FnOnce(Result<()>) + Send + 'static,
    ) {
        self.store_inner(data, Target::Clipboard, Some(Box::new(reply)));
    }

    /// Store to a clipboard.
    ///
    /// Stores to a clipboard on a last observed seat.
    pub fn store_text<D: Into<String>>(&self, text: D) {
        self.store(Text(text.into()));
    }

    /// Store custom data to a primary clipboard.
    ///
    /// Stores data of the provided type to a primary clipboard on a last
    /// observed seat.
    pub fn store_primary<D: AsMimeTypes + Send + 'static>(&self, data: D) {
        self.store_inner(data, Target::Primary, None);
    }

    /// Store to a primary clipboard.
    ///
    /// Stores to a primary clipboard on a last observed seat.
    pub fn store_primary_text<D: Into<String>>(&self, text: D) {
        self.store_primary(Text(text.into()));
    }

    fn load_inner<D: TryFrom<(Vec<u8>, MimeType)> + 'static>(
        &self,
        target: Target,
        allowed: impl Into<Cow<'static, [MimeType]>>,
    ) -> Result<D> {
        let (sender, receiver) = mpsc::channel();
        let deadline = self.request_load(target, allowed.into(), move |result| {
            let _ = sender.send(result);
        });
        let data = receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => read::timed_out(),
                mpsc::RecvTimeoutError::Disconnected => read::worker_stopped(),
            })??;
        D::try_from(data)
            .map_err(|_| Error::new(ErrorKind::Other, "Failed to load data of the requested type."))
    }

    fn request_load(
        &self,
        target: Target,
        allowed: Cow<'static, [MimeType]>,
        reply: impl FnOnce(Result<(Vec<u8>, MimeType)>) + Send + 'static,
    ) -> Instant {
        let deadline = Instant::now() + READ_TIMEOUT;
        if let Some(reply) = ReadReply::new(&self.pending_reads, reply) {
            // The command owns the reply. Rejection or worker shutdown drops it and reports
            // the failure to the caller.
            let _ = self.request_sender.send(worker::Command::Load {
                allowed,
                target,
                deadline,
                reply,
            });
        }
        deadline
    }

    fn store_inner<D: AsMimeTypes + Send + 'static>(
        &self,
        data: D,
        target: Target,
        reply: Option<StoreReply>,
    ) {
        let request = worker::Command::Store(Box::new(data), target, reply);
        // A worker that has stopped hands the request back.
        if let Err(mpsc::SendError(worker::Command::Store(_, _, Some(reply)))) =
            self.request_sender.send(request)
        {
            reply(Err(read::worker_stopped()));
        }
    }
}

impl<T> Drop for Clipboard<T> {
    fn drop(&mut self) {
        // Shutdown smithay-clipboard.
        let _ = self.request_sender.send(worker::Command::Exit);
        if let Some(clipboard_thread) = self.clipboard_thread.take() {
            let _ = clipboard_thread.join();
        }
    }
}
