//! Presents the CEF host's frames: each pane is a child surface of its
//! window, showing DMA-BUFs the host shares, which the compositor imports
//! through linux-dmabuf, or, where the GPU path is unavailable, buffers in
//! shared memory it maps through `wl_shm`.
//!
//! The presenter has a queue of its own on the window's display, so the
//! client thread reads and dispatches its events without the UI thread or
//! any other engine. Buffers are imported asynchronously: a buffer the
//! compositor refuses ends its pane, where a refused immediate import would
//! end the whole connection.

use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    io::Write as _,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    sync::{Arc, OnceLock},
};

use cagents_browser::protocol::{self as wire, PaneId};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::{Backend, ObjectId, ReadEventsGuard},
    delegate_noop, event_created_child,
    protocol::{
        wl_buffer, wl_compositor, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_subcompositor,
        wl_subsurface, wl_surface,
    },
};
use wayland_protocols::wp::{
    linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1 as params, zwp_linux_dmabuf_feedback_v1 as feedback,
        zwp_linux_dmabuf_v1 as dmabuf,
    },
    viewporter::client::{wp_viewport, wp_viewporter},
};

use super::super::{
    PageCorners, SurfacePlacement,
    subsurface::{SharedWayland, SubsurfacePosition, placement_delta},
};

/// Names one buffer of one pane's pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct BufferKey {
    pub pane: PaneId,
    pub pool: u32,
    pub index: u32,
}

/// What the compositor said about a pane's buffers.
pub(super) enum Presentation {
    Imported(BufferKey, wl_buffer::WlBuffer),
    Refused(BufferKey),
    Released(BufferKey),
    /// Whether it imported the browser host's check of GPU frames.
    Checked(bool),
}

/// What a DMA-BUF is imported for.
#[derive(Debug, Clone, Copy)]
enum Import {
    Pane(BufferKey),
    /// The browser host's check of GPU frames, which nothing shows.
    Check,
}

/// A buffer learns its key once the compositor has created it.
#[derive(Default)]
struct BufferData(OnceLock<BufferKey>);

#[derive(Default)]
struct Feedback {
    table: Vec<wire::Format>,
    main_device: Option<u64>,
    formats: HashSet<wire::Format>,
    done: bool,
}

#[derive(Default)]
struct State {
    globals: Vec<(u32, String, u32)>,
    feedback: Feedback,
    presentations: Vec<Presentation>,
    /// Imports the compositor has not answered yet.
    importing: usize,
}

pub(super) struct Presenter {
    display: usize,
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    compositor: wl_compositor::WlCompositor,
    subcompositor: wl_subcompositor::WlSubcompositor,
    viewporter: wp_viewporter::WpViewporter,
    shm: wl_shm::WlShm,
    /// linux-dmabuf and its default feedback, when the compositor has them.
    dmabuf: Option<(dmabuf::ZwpLinuxDmabufV1, feedback::ZwpLinuxDmabufFeedbackV1)>,
    _registry: wl_registry::WlRegistry,
}

impl Presenter {
    /// Binds what presenting needs on the window's display and learns which
    /// DMA-BUF formats the compositor imports, if it imports any. Blocks for
    /// up to two round trips, on the client thread.
    pub(super) fn new(shared: &SharedWayland) -> Result<Self, String> {
        // SAFETY: `shared` keeps the display alive, and every pane surface
        // holds its own `SharedWayland` for as long as it exists.
        let backend = unsafe { Backend::from_foreign_display(shared.display as *mut _) };
        let connection = Connection::from_backend(backend);
        let mut queue = connection.new_event_queue();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let mut state = State::default();
        queue
            .roundtrip(&mut state)
            .map_err(|error| format!("list the compositor's globals: {error}"))?;
        let bind = |name: &str, minimum: u32, maximum: u32| {
            state
                .globals
                .iter()
                .find(|(_, interface, version)| interface == name && *version >= minimum)
                .map(|&(global, _, version)| (global, version.min(maximum)))
                .ok_or_else(|| format!("the compositor has no {name} version {minimum}"))
        };
        // Damage in buffer coordinates needs wl_surface 4, and the default
        // dmabuf feedback needs linux-dmabuf 4.
        let (name, version) = bind("wl_compositor", 4, 6)?;
        let compositor: wl_compositor::WlCompositor = registry.bind(name, version, &handle, ());
        let (name, version) = bind("wl_subcompositor", 1, 1)?;
        let subcompositor: wl_subcompositor::WlSubcompositor =
            registry.bind(name, version, &handle, ());
        let (name, version) = bind("wp_viewporter", 1, 1)?;
        let viewporter: wp_viewporter::WpViewporter = registry.bind(name, version, &handle, ());
        let (name, version) = bind("wl_shm", 1, 1)?;
        let shm: wl_shm::WlShm = registry.bind(name, version, &handle, ());
        // Without linux-dmabuf, frames come in shared memory.
        let dmabuf = match bind("zwp_linux_dmabuf_v1", 4, 5) {
            Ok((name, version)) => {
                let dmabuf: dmabuf::ZwpLinuxDmabufV1 = registry.bind(name, version, &handle, ());
                let feedback = dmabuf.get_default_feedback(&handle, ());
                queue
                    .roundtrip(&mut state)
                    .map_err(|error| format!("read the compositor's DMA-BUF formats: {error}"))?;
                Some((dmabuf, feedback))
            }
            Err(error) => {
                tracing::info!(error, "the browser's frames will come in shared memory");
                None
            }
        };
        Ok(Self {
            display: shared.display,
            connection,
            queue,
            state,
            compositor,
            subcompositor,
            viewporter,
            shm,
            dmabuf,
            _registry: registry,
        })
    }

    /// The device the compositor composites on and the frame formats it
    /// imports there, for the host; none when it imports no DMA-BUF the
    /// host could write, and frames come in shared memory.
    pub(super) fn display(&self) -> Option<wire::Display> {
        self.dmabuf.as_ref()?;
        self.formats()
            .inspect_err(|error| {
                tracing::info!(error, "the browser's frames will come in shared memory");
            })
            .ok()
    }

    fn formats(&self) -> Result<wire::Display, String> {
        let feedback = &self.state.feedback;
        if !feedback.done {
            return Err("the compositor did not describe its DMA-BUF formats".into());
        }
        let main_device = feedback
            .main_device
            .ok_or("the compositor named no main device")?;
        let mut formats: Vec<_> = feedback
            .formats
            .iter()
            .copied()
            .filter(|format| {
                [wire::DRM_FORMAT_ARGB8888, wire::DRM_FORMAT_XRGB8888].contains(&format.fourcc)
            })
            .collect();
        formats.sort_by_key(|format| (format.fourcc, format.modifier));
        if formats.is_empty() {
            return Err("the compositor imports no 8-bit RGB DMA-BUFs".into());
        }
        Ok(wire::Display {
            main_device,
            formats,
        })
    }

    /// Makes one buffer of a pane's pool known to the compositor. A buffer in
    /// shared memory is created at once; a DMA-BUF's import is answered
    /// later, as a [`Presentation`].
    pub(super) fn import(
        &mut self,
        key: BufferKey,
        size: wire::Size,
        fourcc: u32,
        memory: &wire::Memory,
        fds: &[OwnedFd],
    ) -> Result<Option<wl_buffer::WlBuffer>, String> {
        match memory {
            wire::Memory::Dmabuf { modifier, planes } => self
                .import_dmabuf(Import::Pane(key), size, fourcc, *modifier, planes, fds)
                .map(|()| None),
            wire::Memory::Shm { stride } => self.shared(key, size, fourcc, *stride, fds).map(Some),
        }
    }

    /// A buffer in the shared memory of `fds`' one memfd. Anything the
    /// compositor would refuse, which would end the window's whole
    /// connection, is refused here first.
    fn shared(
        &self,
        key: BufferKey,
        size: wire::Size,
        fourcc: u32,
        stride: u32,
        fds: &[OwnedFd],
    ) -> Result<wl_buffer::WlBuffer, String> {
        let [fd] = fds else {
            return Err(format!(
                "a shared-memory buffer arrived with {} descriptors",
                fds.len()
            ));
        };
        let format = match fourcc {
            wire::DRM_FORMAT_ARGB8888 => wl_shm::Format::Argb8888,
            wire::DRM_FORMAT_XRGB8888 => wl_shm::Format::Xrgb8888,
            _ => return Err(format!("a shared-memory buffer has format {fourcc:#x}")),
        };
        let len = u64::from(stride) * u64::from(size.height);
        let (Ok(width), Ok(height), Ok(row_bytes), Ok(len_)) = (
            i32::try_from(size.width),
            i32::try_from(size.height),
            i32::try_from(stride),
            i32::try_from(len),
        ) else {
            return Err("a shared-memory buffer is too large".into());
        };
        if width == 0 || height == 0 || u64::from(stride) < u64::from(size.width) * 4 {
            return Err("a shared-memory buffer's rows don't fit its stride".into());
        }
        match cagents_browser::transport::holds_frame(fd, len) {
            Ok(true) => {}
            Ok(false) => {
                return Err(
                    "a shared-memory buffer is shorter than it says, or could shrink".into(),
                );
            }
            Err(error) => return Err(format!("check a shared-memory buffer: {error}")),
        }
        let handle = self.queue.handle();
        let pool = self.shm.create_pool(fd.as_fd(), len_, &handle, ());
        let data = BufferData::default();
        let _ = data.0.set(key);
        let buffer = pool.create_buffer(0, width, height, row_bytes, format, &handle, data);
        // The buffer keeps the memory mapped.
        pool.destroy();
        Ok(buffer)
    }

    /// Asks the compositor to import a DMA-BUF the browser host copied a GPU
    /// frame into, as it would a pane's, answered later as
    /// [`Presentation::Checked`].
    pub(super) fn check(
        &mut self,
        size: wire::Size,
        fourcc: u32,
        memory: &wire::Memory,
        fds: &[OwnedFd],
    ) -> Result<(), String> {
        let wire::Memory::Dmabuf { modifier, planes } = memory else {
            return Err("the browser host's check of GPU frames isn't a DMA-BUF".into());
        };
        self.import_dmabuf(Import::Check, size, fourcc, *modifier, planes, fds)
    }

    fn import_dmabuf(
        &mut self,
        import: Import,
        size: wire::Size,
        fourcc: u32,
        modifier: u64,
        planes: &[wire::Plane],
        fds: &[OwnedFd],
    ) -> Result<(), String> {
        let Some((dmabuf, _)) = &self.dmabuf else {
            return Err("a DMA-BUF arrived, which this desktop doesn't import".into());
        };
        if planes.is_empty() || planes.len() != fds.len() {
            return Err(format!(
                "a buffer arrived with {} planes and {} descriptors",
                planes.len(),
                fds.len()
            ));
        }
        let (Ok(width), Ok(height)) = (i32::try_from(size.width), i32::try_from(size.height))
        else {
            return Err("a buffer is too large to import".into());
        };
        let parameters = dmabuf.create_params(&self.queue.handle(), import);
        for (index, (plane, fd)) in planes.iter().zip(fds).enumerate() {
            parameters.add(
                fd.as_fd(),
                index as u32,
                plane.offset,
                plane.stride,
                (modifier >> 32) as u32,
                modifier as u32,
            );
        }
        parameters.create(width, height, fourcc, params::Flags::empty());
        self.state.importing += 1;
        Ok(())
    }

    /// Creates a pane's child surface of the window `shared` belongs to, at
    /// the place `position` keeps. One that isn't `visible` maps no frame
    /// until shown: an agent's pane runs off screen, where no widget has
    /// placed it.
    pub(super) fn surface(
        &self,
        shared: SharedWayland,
        placement: SurfacePlacement,
        position: Arc<SubsurfacePosition>,
        visible: bool,
    ) -> Result<PaneSurface, String> {
        if shared.display != self.display {
            return Err("CEF browser panes must all be on one display".into());
        }
        // SAFETY: `shared` keeps the parent alive, and the surface keeps it.
        let parent = unsafe {
            ObjectId::from_ptr(wl_surface::WlSurface::interface(), shared.parent as *mut _)
        }
        .and_then(|id| wl_surface::WlSurface::from_id(&self.connection, id))
        .map_err(|_| "the window's surface is gone".to_owned())?;
        let handle = self.queue.handle();
        let surface = self.compositor.create_surface(&handle, ());
        let subsurface = self
            .subcompositor
            .get_subsurface(&surface, &parent, &handle, ());
        let viewport = self.viewporter.get_viewport(&surface, &handle, ());
        // Input goes to the window, which routes it to the pane's widget.
        let region = self.compositor.create_region(&handle, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        // The pane presents on its own cadence, without the window's commits.
        subsurface.set_desync();
        // Frames are physical pixels, scaled to the pane by the viewport.
        surface.set_buffer_scale(1);
        let pane = PaneSurface {
            corners: Corners {
                maker: CornerMaker {
                    compositor: self.compositor.clone(),
                    subcompositor: self.subcompositor.clone(),
                    viewporter: self.viewporter.clone(),
                    shm: self.shm.clone(),
                    handle: handle.clone(),
                },
                drawn: None,
                left: None,
                right: None,
            },
            surface,
            subsurface,
            viewport,
            slots: HashMap::new(),
            shown: None,
            waiting: None,
            content: (1, 1),
            placement,
            position,
            latched_destination: None,
            latched_source: None,
            visible,
            presented: false,
            _shared: shared,
        };
        pane.position.attach(pane.subsurface.clone());
        pane.position.take_uncommitted();
        pane.surface.commit();
        Ok(pane)
    }

    /// Dispatches what has been read, then returns what the compositor said
    /// about buffers.
    pub(super) fn dispatch(&mut self) -> Result<Vec<Presentation>, String> {
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|error| format!("dispatch the compositor's events: {error}"))?;
        Ok(std::mem::take(&mut self.state.presentations))
    }

    pub(super) fn flush(&self) -> Result<(), String> {
        match self.connection.flush() {
            Ok(()) => Ok(()),
            Err(wayland_client::backend::WaylandError::Io(error))
                if error.kind() == std::io::ErrorKind::WouldBlock =>
            {
                Ok(())
            }
            Err(error) => Err(format!("send to the compositor: {error}")),
        }
    }

    /// Starts a read of the display, or `None` when events wait to be
    /// dispatched first.
    pub(super) fn prepare_read(&self) -> Option<ReadEventsGuard> {
        self.queue.prepare_read()
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        // An answer to an import must not reach this queue once it is gone,
        // and a buffer it creates must not outlive it: wait for the answers
        // and destroy what they created.
        if self.state.importing > 0
            && let Err(error) = self.queue.roundtrip(&mut self.state)
        {
            tracing::debug!(%error, "waiting for the compositor's imports");
        }
        for presentation in self.state.presentations.drain(..) {
            if let Presentation::Imported(_, buffer) = presentation {
                buffer.destroy();
            }
        }
        if let Some((dmabuf, feedback)) = self.dmabuf.take() {
            feedback.destroy();
            dmabuf.destroy();
        }
        self.viewporter.destroy();
        self.subcompositor.destroy();
        let _ = self.flush();
    }
}

/// A buffer of a pane's pool, as the UI holds it.
struct Slot {
    /// Until the compositor has created it.
    buffer: Option<wl_buffer::WlBuffer>,
    /// The compositor reads it; the host must not paint into it.
    held: bool,
    /// Its pool is retired: destroy it once the compositor lets go.
    retired: bool,
}

/// A frame whose buffer the compositor has not created yet.
struct Waiting {
    pool: u32,
    index: u32,
    content: wire::Size,
    damage: Vec<wire::Rect>,
}

/// One pane's child surface and the buffers it presents.
pub(super) struct PaneSurface {
    /// Above the page, and gone before it.
    corners: Corners,
    surface: wl_surface::WlSurface,
    subsurface: wl_subsurface::WlSubsurface,
    viewport: wp_viewport::WpViewport,
    slots: HashMap<(u32, u32), Slot>,
    /// The buffer attached last.
    shown: Option<(u32, u32)>,
    waiting: Option<Waiting>,
    /// The painted part of the buffer attached last, which the viewport's
    /// source rectangle must stay inside.
    content: (u32, u32),
    placement: SurfacePlacement,
    /// Sent from the UI thread: see `SubsurfacePosition`.
    position: Arc<SubsurfacePosition>,
    latched_destination: Option<(i32, i32)>,
    latched_source: Option<(u32, u32, u32, u32)>,
    visible: bool,
    /// At least one imported buffer has been committed to this subsurface.
    presented: bool,
    _shared: SharedWayland,
}

impl PaneSurface {
    /// Whether this surface has committed at least one frame to the compositor.
    pub(super) fn presented(&self) -> bool {
        self.presented
    }

    /// A buffer the host shared, which the presenter is importing.
    pub(super) fn buffer_added(&mut self, pool: u32, index: u32) {
        self.slots.insert(
            (pool, index),
            Slot {
                buffer: None,
                held: false,
                retired: false,
            },
        );
    }

    /// The compositor created a buffer. Returns a buffer the host may paint
    /// into again, if presenting a waiting frame replaced one.
    pub(super) fn imported(
        &mut self,
        pool: u32,
        index: u32,
        buffer: wl_buffer::WlBuffer,
    ) -> Vec<(u32, u32)> {
        match self.slots.get_mut(&(pool, index)) {
            Some(slot) if !slot.retired => slot.buffer = Some(buffer),
            _ => {
                buffer.destroy();
                self.slots.remove(&(pool, index));
                return Vec::new();
            }
        }
        match self.waiting.take() {
            Some(waiting) if (waiting.pool, waiting.index) == (pool, index) => {
                self.present(waiting);
                Vec::new()
            }
            other => {
                self.waiting = other;
                Vec::new()
            }
        }
    }

    /// A frame is ready. Returns the buffers the host may paint into again:
    /// a frame that cannot be shown, or one waiting that this one replaces.
    pub(super) fn frame(
        &mut self,
        pool: u32,
        index: u32,
        content: wire::Size,
        damage: Vec<wire::Rect>,
    ) -> Vec<(u32, u32)> {
        let Some(slot) = self
            .slots
            .get(&(pool, index))
            .filter(|slot| self.visible && !slot.retired)
        else {
            return vec![(pool, index)];
        };
        let mut released = Vec::new();
        let mut frame = Waiting {
            pool,
            index,
            content,
            damage,
        };
        if let Some(replaced) = self.waiting.take() {
            released.push((replaced.pool, replaced.index));
            // The replaced frame's changes were never shown.
            frame.damage = vec![wire::Rect {
                x: 0,
                y: 0,
                width: content.width,
                height: content.height,
            }];
        }
        if slot.buffer.is_some() {
            self.present(frame);
        } else {
            self.waiting = Some(frame);
        }
        released
    }

    fn present(&mut self, frame: Waiting) {
        let Some(buffer) = self
            .slots
            .get_mut(&(frame.pool, frame.index))
            .and_then(|slot| {
                slot.held = true;
                slot.buffer.clone()
            })
        else {
            return;
        };
        // The source rectangle may grow only with the buffer it must fit.
        self.content = (frame.content.width, frame.content.height);
        self.apply_placement();
        self.surface.attach(Some(&buffer), 0, 0);
        for rect in &frame.damage {
            self.surface.damage_buffer(
                rect.x as i32,
                rect.y as i32,
                rect.width as i32,
                rect.height as i32,
            );
        }
        self.surface.commit();
        self.shown = Some((frame.pool, frame.index));
        self.presented = true;
    }

    /// The compositor let go of a buffer. Returns it if the host may paint
    /// into it again.
    pub(super) fn released(&mut self, pool: u32, index: u32) -> Option<(u32, u32)> {
        let slot = self.slots.get_mut(&(pool, index))?;
        slot.held = false;
        if self.shown == Some((pool, index)) {
            self.shown = None;
        }
        if slot.retired {
            if let Some(buffer) = slot.buffer.take() {
                buffer.destroy();
            }
            self.slots.remove(&(pool, index));
            return None;
        }
        Some((pool, index))
    }

    /// The host paints into this pool no more.
    pub(super) fn retire(&mut self, pool: u32) {
        if self
            .waiting
            .as_ref()
            .is_some_and(|waiting| waiting.pool == pool)
        {
            self.waiting = None;
        }
        self.slots.retain(|&(slot_pool, _), slot| {
            if slot_pool != pool {
                return true;
            }
            if slot.held {
                slot.retired = true;
                return true;
            }
            if let Some(buffer) = slot.buffer.take() {
                buffer.destroy();
            }
            false
        });
    }

    /// Unmaps the pane or lets it map with its next frame. Returns a waiting
    /// frame's buffer, which hiding gives back.
    pub(super) fn set_visible(&mut self, visible: bool) -> Option<(u32, u32)> {
        if std::mem::replace(&mut self.visible, visible) == visible || visible {
            return None;
        }
        self.surface.attach(None, 0, 0);
        self.surface.commit();
        self.waiting
            .take()
            .map(|waiting| (waiting.pool, waiting.index))
    }

    pub(super) fn set_placement(&mut self, placement: SurfacePlacement) {
        self.placement = placement;
        if self.apply_placement() {
            self.surface.commit();
        }
    }

    /// Sends what changed of the viewport, against the painted part of the
    /// buffer attached last, just before a commit of this surface. Returns
    /// whether a commit is needed if none was coming: for that, or for a move
    /// the UI thread sent since the last commit.
    fn apply_placement(&mut self) -> bool {
        let delta = placement_delta(
            self.placement,
            self.content,
            self.latched_destination,
            self.latched_source,
        );
        if let Some((width, height)) = delta.destination {
            self.viewport.set_destination(width, height);
            self.latched_destination = Some((width, height));
        }
        if let Some(source) = delta.source {
            self.viewport.set_source(
                f64::from(source.0),
                f64::from(source.1),
                f64::from(source.2),
                f64::from(source.3),
            );
            self.latched_source = Some(source);
        }
        let corners = self
            .corners
            .apply(&self.surface, self.placement)
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "could not round a browser pane's corners");
                false
            });
        let moved = self.position.take_uncommitted();
        corners || moved || delta.destination.is_some() || delta.source.is_some()
    }
}

/// What a corner's surface is made with.
struct CornerMaker {
    compositor: wl_compositor::WlCompositor,
    subcompositor: wl_subcompositor::WlSubcompositor,
    viewporter: wp_viewporter::WpViewporter,
    shm: wl_shm::WlShm,
    handle: QueueHandle<State>,
}

/// The corners of the pane drawn over a page that reaches them, each a child
/// surface of the page's. They stay synchronized with it, so what changes of
/// them shows with the page's next commit, and they move, show and hide with
/// it.
struct Corners {
    maker: CornerMaker,
    /// The corners and the place for them, as last sent.
    drawn: Option<(PageCorners, (i32, i32))>,
    left: Option<Corner>,
    right: Option<Corner>,
}

impl Corners {
    /// Makes the corners those of `placement`, before a commit of `page`.
    /// Returns whether that commit has any of it to apply.
    fn apply(
        &mut self,
        page: &wl_surface::WlSurface,
        placement: SurfacePlacement,
    ) -> Result<bool, String> {
        let size = (placement.logical_width, placement.logical_height);
        // A sliver has no room for them.
        let wanted = placement
            .corners
            .filter(|corners| size.0 >= 2 * corners.side && size.1 >= corners.side)
            .map(|corners| (corners, size));
        if self.drawn == wanted {
            return Ok(false);
        }
        let Some((corners, _)) = wanted else {
            self.clear();
            return Ok(true);
        };
        if !self
            .drawn
            .is_some_and(|(drawn, _)| drawn.same_picture(&corners))
        {
            self.clear();
        }
        // Before drawing: a failure isn't tried again until something changes.
        self.drawn = wanted;
        let top = size.1 - corners.side;
        for (corner, shown, mirrored, x) in [
            (&mut self.left, corners.left, false, 0),
            (&mut self.right, corners.right, true, size.0 - corners.side),
        ] {
            if !shown {
                *corner = None;
                continue;
            }
            let corner = match corner {
                Some(corner) => corner,
                None => corner.insert(self.maker.corner(page, &corners, mirrored)?),
            };
            corner.subsurface.set_position(x, top);
        }
        Ok(true)
    }

    fn clear(&mut self) {
        self.drawn = None;
        self.left = None;
        self.right = None;
    }
}

impl CornerMaker {
    fn corner(
        &self,
        page: &wl_surface::WlSurface,
        corners: &PageCorners,
        mirrored: bool,
    ) -> Result<Corner, String> {
        let picture = corners.draw(mirrored);
        let memory = cagents_browser::transport::frame_memory(picture.len() as u64)
            .map_err(|error| format!("share a corner's picture: {error}"))?;
        std::fs::File::from(
            memory
                .try_clone()
                .map_err(|error| format!("share a corner's picture: {error}"))?,
        )
        .write_all(&picture)
        .map_err(|error| format!("draw a corner: {error}"))?;
        let side = corners.pixels as i32;
        let pool = self
            .shm
            .create_pool(memory.as_fd(), picture.len() as i32, &self.handle, ());
        // It names no buffer of a pane's pool, so nothing waits for its
        // release.
        let buffer = pool.create_buffer(
            0,
            side,
            side,
            side * 4,
            wl_shm::Format::Argb8888,
            &self.handle,
            BufferData::default(),
        );
        pool.destroy();

        let surface = self.compositor.create_surface(&self.handle, ());
        let subsurface = self
            .subcompositor
            .get_subsurface(&surface, page, &self.handle, ());
        let viewport = self.viewporter.get_viewport(&surface, &self.handle, ());
        // Input goes to the window, as the page's does.
        let region = self.compositor.create_region(&self.handle, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        surface.set_buffer_scale(1);
        viewport.set_destination(corners.side, corners.side);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, side, side);
        surface.commit();
        Ok(Corner {
            surface,
            subsurface,
            viewport,
            buffer,
        })
    }
}

/// One corner's surface, which shows one picture for as long as it exists.
struct Corner {
    surface: wl_surface::WlSurface,
    subsurface: wl_subsurface::WlSubsurface,
    viewport: wp_viewport::WpViewport,
    buffer: wl_buffer::WlBuffer,
}

impl Drop for Corner {
    fn drop(&mut self) {
        self.viewport.destroy();
        self.subsurface.destroy();
        self.surface.destroy();
        self.buffer.destroy();
    }
}

impl Drop for PaneSurface {
    fn drop(&mut self) {
        // Unmap first, then destroy the buffers and the roles above them,
        // while the parent is still alive.
        self.surface.attach(None, 0, 0);
        self.surface.commit();
        self.corners.clear();
        for slot in self.slots.values_mut() {
            if let Some(buffer) = slot.buffer.take() {
                buffer.destroy();
            }
        }
        self.position.detach();
        self.viewport.destroy();
        self.subsurface.destroy();
        self.surface.destroy();
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.globals.push((name, interface, version)),
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.retain(|(global, ..)| *global != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<feedback::ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &feedback::ZwpLinuxDmabufFeedbackV1,
        event: feedback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let feedback = &mut state.feedback;
        match event {
            feedback::Event::FormatTable { fd, size } => {
                feedback.table = read_format_table(&fd, size as usize).unwrap_or_else(|error| {
                    tracing::warn!(%error, "could not read the compositor's DMA-BUF format table");
                    Vec::new()
                });
            }
            feedback::Event::MainDevice { device } => {
                feedback.main_device = device_number(&device);
            }
            feedback::Event::TrancheFormats { indices } => {
                for index in indices.chunks_exact(2) {
                    let index = u16::from_ne_bytes([index[0], index[1]]);
                    if let Some(format) = feedback.table.get(usize::from(index)) {
                        feedback.formats.insert(*format);
                    }
                }
            }
            feedback::Event::Done => feedback.done = true,
            _ => {}
        }
    }
}

/// A `dev_t`, as the compositor sends it.
fn device_number(bytes: &[u8]) -> Option<u64> {
    match bytes.len() {
        8 => Some(u64::from_ne_bytes(bytes.try_into().ok()?)),
        4 => Some(u64::from(u32::from_ne_bytes(bytes.try_into().ok()?))),
        _ => None,
    }
}

/// The format table: 16-byte entries of a fourcc, padding and a modifier.
fn read_format_table(fd: &OwnedFd, size: usize) -> std::io::Result<Vec<wire::Format>> {
    if size == 0 {
        return Ok(Vec::new());
    }
    // SAFETY: a private read-only mapping of the table the compositor sent,
    // unmapped before returning.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            fd.as_raw_fd(),
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the mapping is `size` readable bytes until the munmap below.
    let bytes = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), size) };
    let table = parse_format_table(bytes);
    // SAFETY: unmapping exactly the mapping made above.
    unsafe { libc::munmap(mapped.cast::<c_void>(), size) };
    Ok(table)
}

fn parse_format_table(bytes: &[u8]) -> Vec<wire::Format> {
    bytes
        .chunks_exact(16)
        .map(|entry| wire::Format {
            fourcc: u32::from_ne_bytes(entry[0..4].try_into().unwrap_or_default()),
            modifier: u64::from_ne_bytes(entry[8..16].try_into().unwrap_or_default()),
        })
        .collect()
}

impl Dispatch<params::ZwpLinuxBufferParamsV1, Import> for State {
    fn event(
        state: &mut Self,
        parameters: &params::ZwpLinuxBufferParamsV1,
        event: params::Event,
        import: &Import,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.importing = state.importing.saturating_sub(1);
        let presentation = match (event, *import) {
            (params::Event::Created { buffer }, Import::Pane(key)) => {
                if let Some(data) = buffer.data::<BufferData>() {
                    let _ = data.0.set(key);
                }
                Presentation::Imported(key, buffer)
            }
            (params::Event::Created { buffer }, Import::Check) => {
                buffer.destroy();
                Presentation::Checked(true)
            }
            (params::Event::Failed, Import::Pane(key)) => Presentation::Refused(key),
            (params::Event::Failed, Import::Check) => Presentation::Checked(false),
            _ => return,
        };
        state.presentations.push(presentation);
        parameters.destroy();
    }

    event_created_child!(State, params::ZwpLinuxBufferParamsV1, [
        params::EVT_CREATED_OPCODE => (wl_buffer::WlBuffer, BufferData::default()),
    ]);
}

impl Dispatch<wl_buffer::WlBuffer, BufferData> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        data: &BufferData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(key) = data.0.get()
        {
            state.presentations.push(Presentation::Released(*key));
        }
    }
}

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_region::WlRegion);
delegate_noop!(State: ignore wl_subsurface::WlSubsurface);
delegate_noop!(State: ignore wp_viewporter::WpViewporter);
delegate_noop!(State: ignore wp_viewport::WpViewport);
delegate_noop!(State: ignore dmabuf::ZwpLinuxDmabufV1);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_format_table_is_read_as_fourcc_and_modifier_pairs() {
        let mut bytes = Vec::new();
        for (fourcc, modifier) in [
            (wire::DRM_FORMAT_ARGB8888, 0u64),
            (wire::DRM_FORMAT_XRGB8888, 7),
        ] {
            bytes.extend_from_slice(&fourcc.to_ne_bytes());
            bytes.extend_from_slice(&[0; 4]);
            bytes.extend_from_slice(&modifier.to_ne_bytes());
        }
        // A torn trailing entry is ignored.
        bytes.extend_from_slice(&[1, 2, 3]);
        assert_eq!(
            parse_format_table(&bytes),
            vec![
                wire::Format {
                    fourcc: wire::DRM_FORMAT_ARGB8888,
                    modifier: 0
                },
                wire::Format {
                    fourcc: wire::DRM_FORMAT_XRGB8888,
                    modifier: 7
                },
            ]
        );
    }

    #[test]
    fn device_numbers_are_read_in_either_width() {
        assert_eq!(device_number(&0xe200u64.to_ne_bytes()), Some(0xe200));
        assert_eq!(device_number(&0xe200u32.to_ne_bytes()), Some(0xe200));
        assert_eq!(device_number(&[1, 2]), None);
    }
}
