//! The window's Wayland parent that browser engines present each card's child
//! surface in, and where that child sits within it.

use std::{
    any::Any,
    ffi::c_void,
    sync::{Arc, Mutex},
    time::Instant,
};

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::{Backend, ObjectId},
    delegate_noop,
    globals::Global,
    protocol::{
        wl_callback, wl_compositor, wl_region, wl_registry, wl_subcompositor, wl_subsurface,
        wl_surface,
    },
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};

use super::{BrowserError, SurfacePlacement};
use crate::capability::{BrowserUnavailable, MissingWaylandProtocols};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityProbe {
    Pending,
    Available,
    Unavailable(BrowserUnavailable),
}

enum FactoryHost {
    Uninitialized,
    Checking(Box<WaylandPreparation>),
    Ready(Arc<WaylandHost>),
    Unavailable(BrowserUnavailable),
    Retired,
}

/// Factory implemented by the libcosmic Wayland host. It prepares the parent
/// window's protocol globals in bounded UI callbacks, before any engine
/// starts; each engine then creates a card's child surface from them on its
/// own thread, which owns that child for its complete lifetime.
pub trait WaylandSubsurfaceFactory: Send + Sync + 'static {
    /// Engines may register only after this factory has a prepared host.
    fn availability(&self) -> CapabilityProbe;
    /// The prepared parent, which an engine's child surfaces attach to.
    fn shared(&self) -> Result<SharedWayland, BrowserError> {
        Err(BrowserError::Capability(
            BrowserUnavailable::ParentUnavailable,
        ))
    }
}

/// A prepared parent's display and surface. Holding it keeps both alive.
#[derive(Clone)]
pub struct SharedWayland {
    /// The parent's `wl_display`.
    pub(crate) display: usize,
    /// The parent's `wl_surface`.
    pub(crate) parent: usize,
    /// Keeps the prepared parent alive, and lends an engine's own children
    /// its protocol globals.
    pub(super) host: Arc<WaylandHost>,
}

/// Production factory for embedding a browser engine into a child of an existing Wayland
/// `wl_surface` supplied through raw-window-handle 0.6.
///
/// A retained lifetime guard travels with every lease. Protocol globals are prepared in bounded parent UI callbacks before any
/// browser engine starts. The prepared host is then reused across hibernation
/// and restoration cycles. Parent teardown explicitly clears its event queue.
pub struct RawWaylandSubsurfaceFactory {
    display: usize,
    parent_surface: usize,
    lifetime_guard: Arc<dyn Any + Send + Sync>,
    host: Mutex<FactoryHost>,
    probe_span: tracing::Span,
}

impl std::fmt::Debug for RawWaylandSubsurfaceFactory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RawWaylandSubsurfaceFactory")
            .field("display", &format_args!("{:#x}", self.display))
            .field(
                "parent_surface",
                &format_args!("{:#x}", self.parent_surface),
            )
            .finish_non_exhaustive()
    }
}

impl RawWaylandSubsurfaceFactory {
    /// Builds a factory from a shared parent that exposes raw-window-handle
    /// 0.6 handles. Keeping the `Arc` in the factory and every live lease makes
    /// this the preferred safe constructor for libcosmic/winit window owners.
    pub fn from_parent<P>(parent: Arc<P>) -> Result<Self, BrowserError>
    where
        P: HasDisplayHandle + HasWindowHandle + Any + Send + Sync + 'static,
    {
        let display = parent
            .display_handle()
            .map_err(|error| BrowserError::Wayland(format!("parent display handle: {error}")))?
            .as_raw();
        let window = parent
            .window_handle()
            .map_err(|error| BrowserError::Wayland(format!("parent window handle: {error}")))?
            .as_raw();
        let lifetime_guard: Arc<dyn Any + Send + Sync> = parent;

        // SAFETY: the retained Arc is the object which produced both borrowed
        // handles, so it keeps their display and surface alive.
        unsafe { Self::from_raw_handles(display, window, lifetime_guard) }
    }

    /// Builds a factory from copied raw-window-handle 0.6 handles and a guard
    /// retained by the factory and every lease.
    ///
    /// # Safety
    ///
    /// The display and surface must belong to the same Wayland client
    /// connection and remain valid until every lease/browser thread is gone
    /// and `release_parent` explicitly clears the factory protocol state (or
    /// the factory is dropped). Retained factory references after release can
    /// compare identities but cannot recreate or access protocol objects. `lifetime_guard` must either own the
    /// parent directly or be a parent-identified, stateful token paired with an
    /// external owner whose Drop synchronously joins all browser threads before
    /// destroying the parent. An unrelated inert token such as `Arc<()>` does
    /// not satisfy this contract.
    pub unsafe fn from_raw_handles(
        display: RawDisplayHandle,
        window: RawWindowHandle,
        lifetime_guard: Arc<dyn Any + Send + Sync>,
    ) -> Result<Self, BrowserError> {
        let RawDisplayHandle::Wayland(display) = display else {
            return Err(BrowserError::Capability(BrowserUnavailable::NotWayland));
        };
        let RawWindowHandle::Wayland(window) = window else {
            return Err(BrowserError::Capability(BrowserUnavailable::NotWayland));
        };

        Ok(Self {
            display: display.display.as_ptr() as usize,
            parent_surface: window.surface.as_ptr() as usize,
            lifetime_guard,
            host: Mutex::new(FactoryHost::Uninitialized),
            probe_span: tracing::Span::current(),
        })
    }

    pub fn matches_parent(&self, display: RawDisplayHandle, window: RawWindowHandle) -> bool {
        matches!((display, window), (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(window))
            if display.display.as_ptr() as usize == self.display
                && window.surface.as_ptr() as usize == self.parent_surface)
    }

    /// Run only in the parent's serialized UI callbacks. This never reads the
    /// display: Winit owns reading, and this private queue only dispatches
    /// events it has already received. No worker owns an unfinished probe.
    pub fn poll_capability(&self) -> CapabilityProbe {
        let Ok(mut slot) = self.host.lock() else {
            return CapabilityProbe::Unavailable(BrowserUnavailable::InitializationFailed);
        };
        if matches!(*slot, FactoryHost::Uninitialized) {
            match WaylandPreparation::new(
                self.display,
                self.parent_surface,
                self.probe_span.clone(),
            ) {
                Ok(preparation) => *slot = FactoryHost::Checking(Box::new(preparation)),
                Err(reason) => *slot = FactoryHost::Unavailable(reason),
            }
        }
        let ready = match &mut *slot {
            FactoryHost::Ready(_) => return CapabilityProbe::Available,
            FactoryHost::Unavailable(reason) => return CapabilityProbe::Unavailable(*reason),
            FactoryHost::Retired => {
                return CapabilityProbe::Unavailable(BrowserUnavailable::ParentUnavailable);
            }
            FactoryHost::Checking(preparation) => preparation.poll(),
            FactoryHost::Uninitialized => unreachable!(),
        };
        match ready {
            Ok(false) => CapabilityProbe::Pending,
            Ok(true) => {
                let FactoryHost::Checking(preparation) =
                    std::mem::replace(&mut *slot, FactoryHost::Retired)
                else {
                    unreachable!()
                };
                match preparation.finish(self.display, self.lifetime_guard.clone()) {
                    Ok(host) => {
                        *slot = FactoryHost::Ready(Arc::new(host));
                        CapabilityProbe::Available
                    }
                    Err(reason) => {
                        *slot = FactoryHost::Unavailable(reason);
                        CapabilityProbe::Unavailable(reason)
                    }
                }
            }
            Err(reason) => {
                *slot = FactoryHost::Unavailable(reason);
                CapabilityProbe::Unavailable(reason)
            }
        }
    }

    /// Explicitly release every foreign protocol object before the parent
    /// dies, even when a stale UI closure retains an Arc to this factory.
    /// Browser leases must have been joined/dropped first.
    pub fn release_parent(&self) {
        if let Ok(mut slot) = self.host.lock() {
            if let FactoryHost::Checking(preparation) = &*slot {
                preparation.trace_progress("retired");
            }
            *slot = FactoryHost::Retired;
        }
    }

    fn host(&self) -> Result<Arc<WaylandHost>, BrowserError> {
        let slot = self
            .host
            .lock()
            .map_err(|_| BrowserError::Capability(BrowserUnavailable::InitializationFailed))?;
        match &*slot {
            FactoryHost::Ready(host) => Ok(host.clone()),
            FactoryHost::Unavailable(reason) => Err(BrowserError::Capability(*reason)),
            _ => Err(BrowserError::Capability(
                BrowserUnavailable::ParentUnavailable,
            )),
        }
    }
}

impl WaylandSubsurfaceFactory for RawWaylandSubsurfaceFactory {
    fn availability(&self) -> CapabilityProbe {
        let Ok(slot) = self.host.lock() else {
            return CapabilityProbe::Unavailable(BrowserUnavailable::InitializationFailed);
        };
        match &*slot {
            FactoryHost::Ready(_) => CapabilityProbe::Available,
            FactoryHost::Unavailable(reason) => CapabilityProbe::Unavailable(*reason),
            FactoryHost::Retired => {
                CapabilityProbe::Unavailable(BrowserUnavailable::ParentUnavailable)
            }
            _ => CapabilityProbe::Pending,
        }
    }
    fn shared(&self) -> Result<SharedWayland, BrowserError> {
        Ok(SharedWayland {
            display: self.display,
            parent: self.parent_surface,
            host: self.host()?,
        })
    }
}

#[derive(Default)]
pub(super) struct WaylandDispatch {
    globals: Vec<Global>,
    complete: bool,
}
impl Dispatch<wl_registry::WlRegistry, ()> for WaylandDispatch {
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
            } => state.globals.push(Global {
                name,
                interface,
                version,
            }),
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.retain(|global| global.name != name)
            }
            _ => {}
        }
    }
}
impl Dispatch<wl_callback::WlCallback, ()> for WaylandDispatch {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.complete = true;
        }
    }
}

struct BoundGlobals {
    compositor: wl_compositor::WlCompositor,
    subcompositor: wl_subcompositor::WlSubcompositor,
    viewporter: wp_viewporter::WpViewporter,
}
struct WaylandPreparation {
    connection: Connection,
    queue: EventQueue<WaylandDispatch>,
    state: WaylandDispatch,
    registry: wl_registry::WlRegistry,
    _sync: wl_callback::WlCallback,
    parent: wl_surface::WlSurface,
    bound: Option<BoundGlobals>,
    probe_span: tracing::Span,
    started: Instant,
    polls: u32,
    dispatched: u64,
    flush_would_block: u32,
}
impl WaylandPreparation {
    fn new(
        display: usize,
        parent_surface: usize,
        probe_span: tracing::Span,
    ) -> Result<Self, BrowserUnavailable> {
        // SAFETY: the caller runs inside a live parent's UI callback; the app
        // retains and explicitly releases this foreign queue before the owner.
        let backend = unsafe { Backend::from_foreign_display((display as *mut c_void).cast()) };
        let connection = Connection::from_backend(backend);
        let parent_id = unsafe {
            ObjectId::from_ptr(
                wl_surface::WlSurface::interface(),
                (parent_surface as *mut c_void).cast(),
            )
        }
        .map_err(|_| BrowserUnavailable::ParentUnavailable)?;
        let parent = wl_surface::WlSurface::from_id(&connection, parent_id)
            .map_err(|_| BrowserUnavailable::ParentUnavailable)?;
        let queue = connection.new_event_queue();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let sync = connection.display().sync(&handle, ());
        Ok(Self {
            connection,
            queue,
            state: WaylandDispatch::default(),
            registry,
            _sync: sync,
            parent,
            bound: None,
            probe_span,
            started: Instant::now(),
            polls: 0,
            dispatched: 0,
            flush_would_block: 0,
        })
    }

    // Only first poll, stage transitions, errors and retirement emit a record.
    fn trace_progress(&self, event: &'static str) {
        tracing::info!(
            target: "cagents::browser_capability",
            parent: &self.probe_span,
            phase = event,
            sync_stage = if self.bound.is_some() { "bound_sync" } else { "registry_sync" },
            elapsed_ms = self.started.elapsed().as_millis() as u64,
            globals = self.state.globals.len(),
            bound = self.bound.is_some(),
            sync_complete = self.state.complete,
            polls = self.polls,
            dispatched = self.dispatched,
            flush_would_block = self.flush_would_block,
            "browser protocol capability progress"
        );
    }

    fn poll(&mut self) -> Result<bool, BrowserUnavailable> {
        self.polls = self.polls.saturating_add(1);
        let dispatched = match self.queue.dispatch_pending(&mut self.state) {
            Ok(count) => count,
            Err(_) => {
                self.trace_progress("dispatch_error");
                return Err(BrowserUnavailable::InitializationFailed);
            }
        };
        self.dispatched = self.dispatched.saturating_add(dispatched as u64);
        if self.state.complete && self.bound.is_none() {
            self.trace_progress("registry_sync_complete");
            if let Err(reason) = self.bind_required() {
                self.trace_progress("binding_error");
                return Err(reason);
            }
            self.trace_progress("bound_sync_queued");
        } else if self.state.complete {
            self.trace_progress("bound_sync_complete");
        }
        match self.connection.flush() {
            Ok(()) => {}
            Err(wayland_client::backend::WaylandError::Io(error))
                if error.kind() == std::io::ErrorKind::WouldBlock =>
            {
                self.flush_would_block = self.flush_would_block.saturating_add(1);
            }
            Err(_) => {
                self.trace_progress("flush_error");
                return Err(BrowserUnavailable::InitializationFailed);
            }
        }
        if self.polls == 1 {
            self.trace_progress("first_poll");
        }
        Ok(self.state.complete)
    }
    fn bind_required(&mut self) -> Result<(), BrowserUnavailable> {
        let missing = MissingWaylandProtocols::from_advertised(
            self.state
                .globals
                .iter()
                .map(|global| (global.interface.as_str(), global.version)),
        );
        if !missing.is_empty() {
            return Err(BrowserUnavailable::MissingProtocols(missing));
        }
        let handle = self.queue.handle();
        let bind = |name: &str, maximum: u32| {
            self.state
                .globals
                .iter()
                .find(|global| global.interface == name && global.version >= 1)
                .map(|global| (global.name, global.version.min(maximum)))
                .ok_or(BrowserUnavailable::InitializationFailed)
        };
        let (name, version) = bind("wl_compositor", 6)?;
        let compositor: wl_compositor::WlCompositor =
            self.registry.bind(name, version, &handle, ());
        let (name, version) = bind("wl_subcompositor", 1)?;
        let subcompositor: wl_subcompositor::WlSubcompositor =
            self.registry.bind(name, version, &handle, ());
        let (name, version) = bind("wp_viewporter", 1)?;
        let viewporter: wp_viewporter::WpViewporter =
            self.registry.bind(name, version, &handle, ());
        if [compositor.id(), subcompositor.id(), viewporter.id()]
            .iter()
            .any(ObjectId::is_null)
        {
            return Err(BrowserUnavailable::InitializationFailed);
        }
        self.bound = Some(BoundGlobals {
            compositor,
            subcompositor,
            viewporter,
        });
        self.state.complete = false;
        self._sync = self.connection.display().sync(&handle, ());
        Ok(())
    }
    fn finish(
        self,
        display: usize,
        lifetime_guard: Arc<dyn Any + Send + Sync>,
    ) -> Result<WaylandHost, BrowserUnavailable> {
        let bound = self.bound.ok_or(BrowserUnavailable::InitializationFailed)?;
        Ok(WaylandHost {
            display,
            connection: self.connection,
            dispatch: Mutex::new((self.queue, self.state)),
            compositor: bound.compositor,
            subcompositor: bound.subcompositor,
            viewporter: bound.viewporter,
            parent: self.parent,
            _registry: self.registry,
            _lifetime_guard: lifetime_guard,
        })
    }
}

delegate_noop!(WaylandDispatch: ignore wl_compositor::WlCompositor);
delegate_noop!(WaylandDispatch: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(WaylandDispatch: ignore wl_surface::WlSurface);
delegate_noop!(WaylandDispatch: ignore wl_region::WlRegion);
delegate_noop!(WaylandDispatch: ignore wl_subsurface::WlSubsurface);
delegate_noop!(WaylandDispatch: ignore wp_viewporter::WpViewporter);
delegate_noop!(WaylandDispatch: ignore wp_viewport::WpViewport);

pub(super) struct WaylandHost {
    pub(super) display: usize,
    connection: Connection,
    pub(super) dispatch: Mutex<(EventQueue<WaylandDispatch>, WaylandDispatch)>,
    pub(super) compositor: wl_compositor::WlCompositor,
    pub(super) subcompositor: wl_subcompositor::WlSubcompositor,
    pub(super) viewporter: wp_viewporter::WpViewporter,
    pub(super) parent: wl_surface::WlSurface,
    _registry: wl_registry::WlRegistry,
    _lifetime_guard: Arc<dyn Any + Send + Sync>,
}

impl WaylandHost {
    pub(super) fn dispatch_pending(&self) -> Result<(), BrowserError> {
        let mut dispatch = self
            .dispatch
            .lock()
            .map_err(|_| BrowserError::Wayland("Wayland event queue lock was poisoned".into()))?;
        let (event_queue, state) = &mut *dispatch;
        event_queue
            .dispatch_pending(state)
            .map_err(|error| BrowserError::Wayland(format!("dispatch child events: {error}")))?;
        Ok(())
    }

    pub(super) fn flush(&self) -> Result<(), BrowserError> {
        self.connection
            .flush()
            .map_err(|error| BrowserError::Wayland(format!("flush child surface: {error}")))
    }
}

/// Where a pane's child surface sits in its parent window.
///
/// The protocol makes `wl_subsurface.set_position` the parent's state, even
/// for a desynchronized child: the parent's next commit applies it. Smithay,
/// and so niri and COSMIC, keeps it with the child's own state instead, which
/// the child's next commit applies. A move must therefore reach both.
///
/// The UI thread commits the parent, after its widgets update, so it sends
/// the position as the widget places the pane, and that frame's commit
/// carries it. The engine owns the child's commits: before each one it asks
/// [`SubsurfacePosition::take_uncommitted`] whether a position was sent since
/// the child's last commit, and commits for that even when nothing else
/// changed. The placement reaches the engine after the position was sent, so
/// the child commits after it. Asking what the child last committed, rather
/// than comparing with the placement the engine last saw, also covers a pane
/// that slides away and back while it paints: the paint commits the move
/// away, and the return, to a placement the engine already knew, still
/// commits.
///
/// Before, the engine sent the position itself and committed the child only
/// when its viewport changed: a pane that only moved kept its old place on
/// Smithay until its page next painted, so a still page stayed over a
/// neighbour's slot, or short of its own by the last animation step, and
/// elsewhere a position sent after the window's last commit waited for
/// another (#5680).
///
/// The engine attaches the child once it exists, before committing it, and
/// detaches it before destroying it; until then the position is kept, and
/// sent on attaching.
pub struct SubsurfacePosition<S = wl_subsurface::WlSubsurface> {
    state: Mutex<PositionState<S>>,
}

struct PositionState<S> {
    subsurface: Option<S>,
    /// Where the widget last placed the pane.
    requested: (i32, i32),
    /// What the current child was last sent.
    sent: Option<(i32, i32)>,
    /// Whether the child has been sent a position since it last committed.
    uncommitted: bool,
}

/// A child surface that can be moved within its parent.
pub trait Positioned {
    fn set_position(&self, x: i32, y: i32);
}

impl Positioned for wl_subsurface::WlSubsurface {
    fn set_position(&self, x: i32, y: i32) {
        wl_subsurface::WlSubsurface::set_position(self, x, y);
    }
}

impl<S> std::fmt::Debug for SubsurfacePosition<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SubsurfacePosition")
    }
}

impl<S> Default for SubsurfacePosition<S> {
    fn default() -> Self {
        Self {
            state: Mutex::new(PositionState {
                subsurface: None,
                requested: (0, 0),
                sent: None,
                uncommitted: false,
            }),
        }
    }
}

impl<S: Positioned> SubsurfacePosition<S> {
    fn state(&self) -> std::sync::MutexGuard<'_, PositionState<S>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Places the child at `position`, in the parent's logical coordinates.
    /// Called on the UI thread, before the frame whose commit applies it.
    pub(crate) fn place(&self, position: (i32, i32)) {
        let mut state = self.state();
        state.requested = position;
        state.send();
    }

    /// The engine created the pane's child: it goes where the pane was last
    /// placed. The parent's next commit applies that, and the creation; the
    /// engine's announcement that the pane is ready brings one.
    pub(crate) fn attach(&self, subsurface: S) {
        let mut state = self.state();
        state.subsurface = Some(subsurface);
        state.sent = None;
        state.send();
    }

    /// The engine is about to destroy the child: nothing may be sent to it
    /// from here on.
    pub(crate) fn detach(&self) {
        let mut state = self.state();
        state.subsurface = None;
        state.sent = None;
        state.uncommitted = false;
    }

    /// The engine is about to commit the child: returns whether it was sent a
    /// position since its last commit, which a compositor applying the
    /// position with the child needs a commit for. A position sent after this
    /// returns still counts toward the next one.
    pub(crate) fn take_uncommitted(&self) -> bool {
        std::mem::take(&mut self.state().uncommitted)
    }
}

impl<S: Positioned> PositionState<S> {
    fn send(&mut self) {
        if let Some(subsurface) = &self.subsurface
            && self.sent != Some(self.requested)
        {
            subsurface.set_position(self.requested.0, self.requested.1);
            self.sent = Some(self.requested);
            self.uncommitted = true;
        }
    }
}

/// The viewport requests a placement still needs, given what was already
/// sent. The position is the UI thread's: see [`SubsurfacePosition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PlacementDelta {
    pub destination: Option<(i32, i32)>,
    pub source: Option<(u32, u32, u32, u32)>,
}

/// Diffs a placement against the latched protocol state.
///
/// A workspace pan moves every card every frame while their sizes and clips
/// stay put, so re-sending an unchanged destination or source rectangle is pure
/// protocol traffic. Keeping this pure also makes the clipping arithmetic -
/// the part that can raise `out_of_buffer` and kill the connection - testable
/// without a compositor.
pub(crate) fn placement_delta(
    placement: SurfacePlacement,
    buffer: (u32, u32),
    latched_destination: Option<(i32, i32)>,
    latched_source: Option<(u32, u32, u32, u32)>,
) -> PlacementDelta {
    let destination = (
        placement.logical_width.max(1),
        placement.logical_height.max(1),
    );
    let source = clamp_source(placement, buffer);
    PlacementDelta {
        destination: (latched_destination != Some(destination)).then_some(destination),
        source: (latched_source != Some(source)).then_some(source),
    }
}

/// Confines a placement's source rectangle to a buffer of size `buffer`.
///
/// `wp_viewport` raises `out_of_buffer` for a source rectangle that leaves the
/// attached buffer, which would kill the whole Wayland connection. The only
/// window in which the requested rectangle can exceed the buffer is between a
/// widget growing and the engine presenting at the new size, so clamping costs at
/// most one frame of slightly over-scaled content.
pub(super) fn clamp_source(
    placement: SurfacePlacement,
    buffer: (u32, u32),
) -> (u32, u32, u32, u32) {
    let (width, height) = (buffer.0.max(1), buffer.1.max(1));
    let x = placement.source_x.min(width - 1);
    let y = placement.source_y.min(height - 1);
    (
        x,
        y,
        placement.source_width.clamp(1, width - x),
        placement.source_height.clamp(1, height - y),
    )
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::browser) fn clipped(
        source_x: u32,
        source_y: u32,
        source_width: u32,
        source_height: u32,
    ) -> SurfacePlacement {
        SurfacePlacement {
            logical_x: 10,
            logical_y: 20,
            logical_width: source_width.max(1) as i32,
            logical_height: source_height.max(1) as i32,
            source_x,
            source_y,
            source_width,
            source_height,
            scrolled_by: 0,
        }
    }

    #[test]
    fn a_fitting_source_rectangle_is_passed_through_unchanged() {
        assert_eq!(
            clamp_source(clipped(40, 10, 200, 300), (480, 600)),
            (40, 10, 200, 300)
        );
    }

    #[test]
    fn a_source_rectangle_never_leaves_the_attached_buffer() {
        // A card that grew before Servo presented at the new size: the
        // requested rectangle must be cropped, never committed as-is, because
        // wp_viewport answers out_of_buffer by killing the connection.
        assert_eq!(
            clamp_source(clipped(0, 0, 900, 1200), (480, 600)),
            (0, 0, 480, 600)
        );
        assert_eq!(
            clamp_source(clipped(400, 500, 200, 300), (480, 600)),
            (400, 500, 80, 100)
        );
        // Even a source origin past the end of the buffer stays committable.
        let (x, y, width, height) = clamp_source(clipped(9_000, 9_000, 10, 10), (480, 600));
        assert!(x < 480 && y < 600 && x + width <= 480 && y + height <= 600);
        assert!(width >= 1 && height >= 1);
    }

    #[test]
    fn a_pan_that_only_moves_the_card_sends_no_viewport_requests() {
        let placement = clipped(0, 0, 480, 600);
        let buffer = (480, 600);
        let latched = placement_delta(placement, buffer, None, None);
        assert!(latched.destination.is_some() && latched.source.is_some());

        let moved = SurfacePlacement {
            logical_x: placement.logical_x + 7,
            ..placement
        };
        // The UI thread sends the move, so no viewport request is sent again.
        assert_eq!(
            placement_delta(moved, buffer, latched.destination, latched.source),
            PlacementDelta::default()
        );
    }

    /// Records the positions sent, as the parent's next commit would see them.
    #[derive(Clone, Default)]
    struct Child(Arc<Mutex<Vec<(i32, i32)>>>);

    impl Positioned for Child {
        fn set_position(&self, x: i32, y: i32) {
            self.0.lock().unwrap().push((x, y));
        }
    }

    impl Child {
        fn sent(&self) -> Vec<(i32, i32)> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    #[test]
    fn a_placement_moves_the_child_at_once_on_the_placing_thread() {
        let position = SubsurfacePosition::default();
        let child = Child::default();
        position.attach(child.clone());
        assert_eq!(child.sent(), [(0, 0)]);
        // The UI thread commits the parent after this returns, so the move
        // must already be sent: nothing later may be left to carry it.
        position.place((800, 44));
        assert_eq!(child.sent(), [(800, 44)]);
        // An unchanged placement sends nothing.
        position.place((800, 44));
        assert!(child.sent().is_empty());
    }

    #[test]
    fn a_child_created_later_goes_where_the_pane_was_last_placed() {
        let position = SubsurfacePosition::default();
        position.place((10, 20));
        position.place((830, 44));
        let child = Child::default();
        position.attach(child.clone());
        assert_eq!(child.sent(), [(830, 44)]);
    }

    #[test]
    fn a_detached_child_is_sent_nothing_and_its_replacement_is_placed_afresh() {
        let position = SubsurfacePosition::default();
        let first = Child::default();
        position.attach(first.clone());
        position.place((830, 44));
        first.sent();
        position.detach();
        position.place((30, 44));
        assert!(first.sent().is_empty());
        // A pane restored from hibernation gets a new child, which the
        // compositor places at its origin until told otherwise.
        let second = Child::default();
        position.attach(second.clone());
        assert_eq!(second.sent(), [(30, 44)]);
    }

    #[test]
    fn a_move_counts_until_the_child_next_commits() {
        let position = SubsurfacePosition::default();
        let child = Child::default();
        position.attach(child.clone());
        // Creation commits the child at its first position.
        assert!(position.take_uncommitted());
        assert!(!position.take_uncommitted());
        position.place((800, 44));
        assert!(position.take_uncommitted());
        // An unchanged placement sends nothing, so needs no commit.
        position.place((800, 44));
        assert!(!position.take_uncommitted());
        position.detach();
        position.place((30, 44));
        assert!(!position.take_uncommitted());
    }

    #[test]
    fn a_pane_moved_away_and_back_while_painting_still_commits_its_return() {
        // The strip slides a pane from A to B and back before its engine
        // reads the placement, while a paint commits the child: that commit
        // applied B on a compositor that keeps the position with the child.
        // The engine's latest placement is A again, the one it last saw, so
        // only the record of what the child committed can tell it to commit.
        let position = SubsurfacePosition::default();
        let child = Child::default();
        position.place((800, 44));
        position.attach(child.clone());
        position.take_uncommitted();
        position.place((30, 44));
        assert!(position.take_uncommitted(), "the paint's commit applies B");
        position.place((800, 44));
        assert_eq!(child.sent(), [(800, 44), (30, 44), (800, 44)]);
        assert!(
            position.take_uncommitted(),
            "the return to A needs a commit"
        );
    }

    #[test]
    fn an_unchanged_placement_needs_no_requests_at_all() {
        let placement = clipped(12, 34, 100, 200);
        let buffer = (480, 600);
        let first = placement_delta(placement, buffer, None, None);
        assert_eq!(
            placement_delta(placement, buffer, first.destination, first.source),
            PlacementDelta::default()
        );
    }

    #[test]
    fn growing_the_buffer_relatches_the_source_rectangle() {
        // The clip the widget asked for is remembered, so the first present at
        // the grown size restores the full requested region.
        let placement = clipped(0, 0, 900, 1200);
        let cropped = placement_delta(placement, (480, 600), None, None);
        assert_eq!(cropped.source, Some((0, 0, 480, 600)));

        let grown = placement_delta(placement, (900, 1200), cropped.destination, cropped.source);
        assert_eq!(grown.source, Some((0, 0, 900, 1200)));
        assert_eq!(grown.destination, None);
    }
}

#[cfg(all(test, feature = "browser-protocol-fixture"))]
#[path = "protocol_fixture.rs"]
mod protocol_fixture;
