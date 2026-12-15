//! The child surface Servo renders a card into, through its own EGL context.
//!
//! Each card leases a Wayland child of the window from the shared
//! [`WaylandSubsurfaceFactory`] and hands it to Servo as a native window for a
//! `WindowRenderingContext`, so Servo's own swaps present on it.

use std::{cell::Cell, ffi::c_void, ptr::NonNull, rc::Rc, sync::Arc};

use raw_window_handle::{
    DisplayHandle, HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
    WaylandDisplayHandle, WaylandWindowHandle, WindowHandle,
};
use wayland_client::{
    Proxy,
    protocol::{wl_subsurface, wl_surface},
};
use wayland_protocols::wp::viewporter::client::wp_viewport;

use super::super::{
    BrowserError, PhysicalViewport, SurfacePlacement,
    fallback::{SubsurfacePosition, WaylandHost, WaylandSubsurfaceFactory, placement_delta},
};

/// Owner of a Wayland child `wl_surface`/`wl_subsurface` created in an
/// externally-rendered mode. The implementation must suppress iced swapchain
/// creation for this child, drive the child's own commits without ever
/// committing the parent, and destroy the native child only after Servo's
/// rendering context is dropped.
pub(crate) trait WaylandSubsurfaceLease: HasDisplayHandle + HasWindowHandle {
    /// Sizes the child, clips the region of Servo's buffer it presents and
    /// commits a move the UI thread sent through `SubsurfacePosition`.
    fn set_geometry(&self, placement: SurfacePlacement) -> Result<(), BrowserError>;

    fn set_visible(&self, visible: bool) -> Result<(), BrowserError>;

    /// Latches viewport state that must be applied atomically with the buffer
    /// the rendering context is about to attach. `buffer` is that buffer's
    /// physical size, queried from the current draw surface after painting
    /// rather than inferred from a requested resize: a `wp_viewport` source
    /// rectangle may never leave the
    /// attached buffer, so a grown source rectangle can only be committed
    /// together with the grown buffer.
    fn before_present(&self, buffer: PhysicalViewport) -> Result<(), BrowserError>;

    /// Drains queued events and flushes this child's protocol traffic.
    fn flush(&self) -> Result<(), BrowserError>;

    /// Dispatch events already read from the shared Wayland connection into
    /// this lease's private queue. Implementations without a queue may ignore
    /// this operation.
    fn dispatch_pending(&self) -> Result<(), BrowserError> {
        Ok(())
    }
}

struct WaylandLease {
    host: Arc<WaylandHost>,
    surface: wl_surface::WlSurface,
    subsurface: wl_subsurface::WlSubsurface,
    viewport: wp_viewport::WpViewport,
    visible: Cell<bool>,
    /// Last requested placement. Re-latched whenever the attached buffer grows
    /// enough for its source rectangle to fit.
    placement: Cell<SurfacePlacement>,
    /// Physical size of the buffer the compositor currently holds for this
    /// child. `wp_viewport` raises `out_of_buffer` when a committed source
    /// rectangle leaves the attached buffer, and the buffer only reaches a new
    /// size once Servo has actually presented at it.
    attached: Cell<(u32, u32)>,
    /// Sent from the UI thread: see `SubsurfacePosition`.
    position: Arc<SubsurfacePosition>,
    /// Viewport state already sent, so a pan that only moves the card does
    /// not re-send an unchanged source rectangle or destination every frame.
    latched_destination: Cell<Option<(i32, i32)>>,
    latched_source: Cell<Option<(u32, u32, u32, u32)>>,
}

impl WaylandLease {
    fn create(
        host: Arc<WaylandHost>,
        viewport_size: PhysicalViewport,
        scale_factor: f32,
        position: Arc<SubsurfacePosition>,
    ) -> Result<Self, BrowserError> {
        let queue = host
            .dispatch
            .lock()
            .map_err(|_| BrowserError::Wayland("Wayland event queue lock was poisoned".into()))?
            .0
            .handle();
        let surface = host.compositor.create_surface(&queue, ());
        if surface.id().is_null() {
            return Err(BrowserError::Wayland(
                "wl_compositor could not create the Servo child surface".into(),
            ));
        }
        let subsurface = host
            .subcompositor
            .get_subsurface(&surface, &host.parent, &queue, ());
        if subsurface.id().is_null() {
            surface.destroy();
            return Err(BrowserError::Wayland(
                "wl_subcompositor could not create the Servo child subsurface".into(),
            ));
        }
        let viewport = host.viewporter.get_viewport(&surface, &queue, ());
        if viewport.id().is_null() {
            subsurface.destroy();
            surface.destroy();
            return Err(BrowserError::Wayland(
                "wp_viewporter could not create the Servo child viewport".into(),
            ));
        }

        // A wl_surface's default input region is infinite, so the compositor
        // would deliver pointer and touch enter to this child. Its connection
        // wrapper binds no wl_seat and delegate_noop!s every interface, so
        // those events would be dropped instead of reaching the iced widget.
        // An empty region keeps all input on libcosmic's parent surface, where
        // iced routes it through BrowserWidget::update.
        let region = host.compositor.create_region(&queue, ());
        if region.id().is_null() {
            viewport.destroy();
            subsurface.destroy();
            surface.destroy();
            return Err(BrowserError::Wayland(
                "wl_compositor could not create the Servo child input region".into(),
            ));
        }
        surface.set_input_region(Some(&region));
        // set_input_region has copy semantics, so the region object is dead
        // weight from here on.
        region.destroy();

        // Desynchronize the child. A synchronized subsurface only presents when
        // the parent commits, which would force browser threads to commit
        // libcosmic's own toplevel and thereby present whatever iced/winit has
        // staged for its next frame. The browser is not required to be
        // pixel-synchronised with iced: it has its own paint cadence, so its
        // buffer and viewport state apply on its own commit.
        //
        // wl_subsurface.set_position is parent state in either mode, so the
        // UI thread sends it, before the parent commit that applies it, and
        // a move commits this child too: see `SubsurfacePosition`.
        subsurface.set_desync();

        // A unit buffer scale plus a viewport destination preserves the exact
        // physical Servo buffer while supporting fractional logical scaling.
        if surface.version() >= 3 {
            surface.set_buffer_scale(1);
        }
        let lease = Self {
            host,
            surface,
            subsurface,
            viewport,
            visible: Cell::new(true),
            placement: Cell::new(SurfacePlacement::unclipped(viewport_size, scale_factor)),
            attached: Cell::new((viewport_size.width, viewport_size.height)),
            position,
            latched_destination: Cell::new(None),
            latched_source: Cell::new(None),
        };
        lease.position.attach(lease.subsurface.clone());
        lease.apply_placement(lease.attached.get());
        lease.surface.commit();
        lease.host.flush()?;
        Ok(lease)
    }

    /// Sends the viewport state implied by the current placement against a
    /// buffer of size `buffer`, skipping requests whose value has not changed,
    /// just before a commit of this surface. Returns whether any of it
    /// changed, or the UI thread moved the child since its last commit, and
    /// so a commit is needed if none was coming.
    fn apply_placement(&self, buffer: (u32, u32)) -> bool {
        let delta = placement_delta(
            self.placement.get(),
            buffer,
            self.latched_destination.get(),
            self.latched_source.get(),
        );
        if let Some((width, height)) = delta.destination {
            self.viewport.set_destination(width, height);
            self.latched_destination.set(Some((width, height)));
        }
        if let Some(source) = delta.source {
            self.viewport.set_source(
                f64::from(source.0),
                f64::from(source.1),
                f64::from(source.2),
                f64::from(source.3),
            );
            self.latched_source.set(Some(source));
        }
        let moved = self.position.take_uncommitted();
        moved || delta.destination.is_some() || delta.source.is_some()
    }
}

impl HasDisplayHandle for WaylandLease {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, raw_window_handle::HandleError> {
        let display = NonNull::new(self.host.display as *mut c_void)
            .expect("validated non-null Wayland display handle");
        let raw = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display));
        // SAFETY: the host retains the parent display owner for this borrow.
        Ok(unsafe { DisplayHandle::borrow_raw(raw) })
    }
}

impl HasWindowHandle for WaylandLease {
    fn window_handle(&self) -> Result<WindowHandle<'_>, raw_window_handle::HandleError> {
        let surface = NonNull::new(self.surface.id().as_ptr().cast::<c_void>())
            .expect("live child surface has a native wl_proxy");
        let raw = RawWindowHandle::Wayland(WaylandWindowHandle::new(surface));
        // SAFETY: the wl_surface proxy is retained by this lease for the borrow.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

impl WaylandSubsurfaceLease for WaylandLease {
    fn set_geometry(&self, placement: SurfacePlacement) -> Result<(), BrowserError> {
        self.placement.set(placement);
        // The child is desynchronized, so its own commit applies the viewport
        // state immediately. The source rectangle is clamped to the buffer the
        // compositor already holds, because there is no new buffer to widen it.
        if self.apply_placement(self.attached.get()) {
            self.surface.commit();
        }
        Ok(())
    }

    fn set_visible(&self, visible: bool) -> Result<(), BrowserError> {
        if self.visible.replace(visible) == visible {
            return Ok(());
        }
        if !visible {
            // A null attachment unmaps the child without a software buffer or
            // readback. Runtime throttling prevents Servo from repainting it.
            self.surface.attach(None, 0, 0);
            self.surface.commit();
        }
        Ok(())
    }

    fn before_present(&self, buffer: PhysicalViewport) -> Result<(), BrowserError> {
        // The current EGL draw buffer, rather than the requested context size,
        // is about to attach atomically with any viewport state pending
        // here, so this is the only point at which a grown source rectangle can
        // be latched without risking `out_of_buffer`. No commit: the rendering
        // context's present issues the attach and the commit.
        let buffer = (buffer.width, buffer.height);
        self.attached.set(buffer);
        self.apply_placement(buffer);
        Ok(())
    }

    fn flush(&self) -> Result<(), BrowserError> {
        self.dispatch_pending()?;
        self.host.flush()
    }

    fn dispatch_pending(&self) -> Result<(), BrowserError> {
        self.host.dispatch_pending()
    }
}

impl Drop for WaylandLease {
    fn drop(&mut self) {
        // Servo's WindowRenderingContext is declared before the lease in
        // FallbackSurface, so it is gone before these native objects are torn
        // down. Explicitly unmap the child, then destroy protocol roles in
        // dependency order while the retained parent is still valid. The
        // desynchronized child's own commit unmaps it; the parent is never
        // committed from a browser thread.
        self.surface.attach(None, 0, 0);
        self.surface.commit();
        self.position.detach();
        self.viewport.destroy();
        self.subsurface.destroy();
        self.surface.destroy();
        let _ = self.host.flush();
    }
}

pub(crate) struct FallbackSurface {
    pub context: Rc<servo::WindowRenderingContext>,
    pub lease: Box<dyn WaylandSubsurfaceLease>,
}

#[link(name = "EGL")]
unsafe extern "C" {
    fn eglGetCurrentDisplay() -> *mut c_void;
    fn eglGetCurrentSurface(which: i32) -> *mut c_void;
    fn eglQuerySurface(
        display: *mut c_void,
        surface: *mut c_void,
        attribute: i32,
        value: *mut i32,
    ) -> u32;
    fn eglChooseConfig(
        display: *mut c_void,
        attributes: *const i32,
        configs: *mut *mut c_void,
        config_size: i32,
        count: *mut i32,
    ) -> u32;
    fn eglGetConfigAttrib(
        display: *mut c_void,
        config: *mut c_void,
        attribute: i32,
        value: *mut i32,
    ) -> u32;
    fn eglSwapInterval(display: *mut c_void, interval: i32) -> u32;
    fn eglGetError() -> u32;
}

const EGL_CONFIG_ID: i32 = 0x3028;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_MIN_SWAP_INTERVAL: i32 = 0x303b;
const EGL_MAX_SWAP_INTERVAL: i32 = 0x303c;
const EGL_NONE: i32 = 0x3038;
const EGL_DRAW: i32 = 0x3059;

fn query_draw_buffer_size(
    mut query: impl FnMut(i32) -> Result<i32, BrowserError>,
) -> Result<PhysicalViewport, BrowserError> {
    let width = query(EGL_WIDTH)?;
    let height = query(EGL_HEIGHT)?;
    if width <= 0 || height <= 0 {
        return Err(BrowserError::Wayland(format!(
            "Servo EGL draw surface has invalid dimensions {width}x{height}"
        )));
    }
    Ok(PhysicalViewport::new(width as u32, height as u32))
}

fn require_zero_swap_interval(minimum: i32, maximum: i32) -> Result<(), BrowserError> {
    if minimum <= 0 && maximum >= 0 {
        Ok(())
    } else {
        Err(BrowserError::Wayland(format!(
            "Servo EGL draw surface requires swap interval {minimum}..={maximum}; interval zero is required to keep hidden browser cards responsive"
        )))
    }
}

impl FallbackSurface {
    pub(crate) fn create(
        factory: &Arc<dyn WaylandSubsurfaceFactory>,
        viewport: PhysicalViewport,
        scale_factor: f32,
        position: Arc<SubsurfacePosition>,
    ) -> Result<Self, BrowserError> {
        let lease: Box<dyn WaylandSubsurfaceLease> = Box::new(WaylandLease::create(
            factory.shared()?.host,
            viewport,
            scale_factor,
            position,
        )?);
        let display = lease
            .display_handle()
            .map_err(|error| BrowserError::Wayland(error.to_string()))?;
        let window = lease
            .window_handle()
            .map_err(|error| BrowserError::Wayland(error.to_string()))?;
        let context = servo::WindowRenderingContext::new(
            display,
            window,
            dpi::PhysicalSize::new(viewport.width, viewport.height),
        )
        .map_err(|error| BrowserError::Wayland(format!("hardware Servo context: {error:?}")))?;
        let rendering = Self {
            context: Rc::new(context),
            lease,
        };
        rendering.prepare_for_paint()?;
        rendering.validate_swap_interval()?;
        Ok(rendering)
    }

    /// The requested window size can advance while EGL retains an older
    /// backbuffer. Query after painting, before setting the viewport source:
    /// these are the dimensions of the buffer the next swap will attach.
    pub(crate) fn draw_buffer_size(&self) -> Result<PhysicalViewport, BrowserError> {
        // SAFETY: paint runs on this context's owning browser thread with its
        // EGL draw surface current. No opaque handle is dereferenced; each
        // query writes to a live local integer.
        unsafe {
            let display = eglGetCurrentDisplay();
            let surface = eglGetCurrentSurface(EGL_DRAW);
            if display.is_null() || surface.is_null() {
                return Err(BrowserError::Wayland(
                    "no current Servo EGL draw surface".into(),
                ));
            }
            query_draw_buffer_size(|attribute| {
                let mut value = 0;
                if eglQuerySurface(display, surface, attribute, &mut value) == 0 {
                    return Err(BrowserError::Wayland(format!(
                        "query Servo EGL draw-surface dimensions: {:#x}",
                        eglGetError()
                    )));
                }
                Ok(value)
            })
        }
    }

    /// EGL silently clamps a requested swap interval to the selected config's
    /// range. A successful eglSwapInterval(0) is therefore insufficient: reject
    /// a surface that requires frame pacing before any page can paint into it.
    fn validate_swap_interval(&self) -> Result<(), BrowserError> {
        // SAFETY: prepare_for_paint selected our live EGL draw surface on this
        // thread. Every output pointer below refers to a live initialized
        // local, and each attribute array is terminated with EGL_NONE.
        unsafe {
            let display = eglGetCurrentDisplay();
            let surface = eglGetCurrentSurface(EGL_DRAW);
            let mut config_id = 0;
            if display.is_null()
                || surface.is_null()
                || eglQuerySurface(display, surface, EGL_CONFIG_ID, &mut config_id) == 0
            {
                return Err(BrowserError::Wayland(format!(
                    "query Servo EGL draw-surface config: {:#x}",
                    eglGetError()
                )));
            }
            let attributes = [EGL_CONFIG_ID, config_id, EGL_NONE];
            let mut config = std::ptr::null_mut();
            let mut count = 0;
            if eglChooseConfig(display, attributes.as_ptr(), &mut config, 1, &mut count) == 0
                || count != 1
                || config.is_null()
            {
                return Err(BrowserError::Wayland(format!(
                    "resolve Servo EGL draw-surface config: {:#x}",
                    eglGetError()
                )));
            }
            let mut minimum = 0;
            let mut maximum = 0;
            if eglGetConfigAttrib(display, config, EGL_MIN_SWAP_INTERVAL, &mut minimum) == 0
                || eglGetConfigAttrib(display, config, EGL_MAX_SWAP_INTERVAL, &mut maximum) == 0
            {
                return Err(BrowserError::Wayland(format!(
                    "query Servo EGL swap-interval range: {:#x}",
                    eglGetError()
                )));
            }
            require_zero_swap_interval(minimum, maximum)
        }
    }

    /// Keep presentation independent of a compositor frame callback. A hidden
    /// Wayland child is allowed to retain such a callback indefinitely. Waiting
    /// for it in EGL would block the shared Servo thread, including the command
    /// that makes the child visible again and every other browser card.
    ///
    /// Servo's new-frame notifications and the engine animation cadence already
    /// pace paints. Interval zero makes Mesa use a display sync callback instead
    /// of a visibility-dependent surface callback. Apply it before the first
    /// paint and each later paint because resizing can recreate the EGL surface
    /// with its default swap interval.
    pub(crate) fn prepare_for_paint(&self) -> Result<(), BrowserError> {
        use servo::RenderingContext;

        self.context.make_current().map_err(|error| {
            BrowserError::Wayland(format!("make Servo context current: {error:?}"))
        })?;
        // SAFETY: WindowRenderingContext is an EGL Wayland context, owned by
        // this browser thread, and make_current above selected its live draw
        // surface. EGL handles are opaque; no pointer is dereferenced here.
        unsafe {
            let display = eglGetCurrentDisplay();
            if display.is_null() || eglSwapInterval(display, 0) == 0 {
                return Err(BrowserError::Wayland(format!(
                    "disable visibility-dependent EGL swap throttling: {:#x}",
                    eglGetError()
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::fallback::{clamp_source, tests::clipped};
    use super::*;

    #[test]
    fn draw_surface_must_support_zero_before_any_paint() {
        assert!(require_zero_swap_interval(0, 1).is_ok());
        assert!(require_zero_swap_interval(0, 0).is_ok());

        // EGL reports success when zero is clamped to this config's minimum.
        // Accepting it would keep the shared engine's hidden-surface deadlock.
        let error = require_zero_swap_interval(1, 1).unwrap_err();
        assert!(error.to_string().contains("requires swap interval 1..=1"));
        assert!(require_zero_swap_interval(2, 4).is_err());
        assert!(require_zero_swap_interval(-1, -1).is_err());
    }
    fn observed_draw_size(width: i32, height: i32) -> PhysicalViewport {
        query_draw_buffer_size(|attribute| match attribute {
            EGL_WIDTH => Ok(width),
            EGL_HEIGHT => Ok(height),
            _ => panic!("unexpected EGL attribute"),
        })
        .unwrap()
    }

    #[test]
    fn an_egl_backbuffer_can_lag_a_requested_resize() {
        // Captured native sequence: the requested 950x895 viewport is ready,
        // but Mesa's next swap still attaches its existing 1280x800 buffer.
        let requested = clipped(0, 0, 950, 895);
        let draw = observed_draw_size(1280, 800);
        let pending = placement_delta(requested, (draw.width, draw.height), None, None);
        assert_eq!(pending.source, Some((0, 0, 950, 800)));
        let resized = observed_draw_size(950, 895);
        let next = placement_delta(
            requested,
            (resized.width, resized.height),
            pending.destination,
            pending.source,
        );
        assert_eq!(next.source, Some((0, 0, 950, 895)));
    }

    #[test]
    fn a_shrunk_draw_buffer_clamps_nonzero_clip_origins() {
        let draw = observed_draw_size(640, 480);
        assert_eq!(
            clamp_source(clipped(600, 450, 200, 300), (draw.width, draw.height)),
            (600, 450, 40, 30)
        );
    }

    #[test]
    fn invalid_egl_draw_sizes_are_not_normalized_into_a_presentable_pixel() {
        for (width, height) in [(0, 800), (1280, 0), (-1, 800), (1280, -1)] {
            assert!(
                query_draw_buffer_size(|attribute| Ok(if attribute == EGL_WIDTH {
                    width
                } else {
                    height
                }))
                .is_err()
            );
        }
        let mut queries = 0;
        let error = query_draw_buffer_size(|_| {
            queries += 1;
            Err(BrowserError::Wayland("query failed".into()))
        })
        .unwrap_err();
        assert_eq!(queries, 1);
        assert!(error.to_string().contains("query failed"));
    }
}
