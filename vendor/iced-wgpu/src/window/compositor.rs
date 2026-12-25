//! Connect a window with a renderer.
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use wgpu::Backends;

use crate::core::{Color, Size};
use crate::graphics::color;
use crate::graphics::compositor;
use crate::graphics::error;
use crate::graphics::{self, Shell, Viewport};
use crate::settings::{self, Settings};
use crate::{Engine, Renderer};

#[cfg(wayland_platform)]
use super::wayland::get_wayland_device_ids;
#[cfg(wayland_platform)]
use super::x11::get_x11_device_ids;

/// A window graphics backend for iced powered by `wgpu`.
pub struct Compositor {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    format: wgpu::TextureFormat,
    alpha_mode: wgpu::CompositeAlphaMode,
    /// Whether surfaces may be presented as opaque; see [`Surface`].
    opaque_supported: bool,
    engine: Engine,
    /// The longest side of a texture, and so of a surface, the device takes.
    max_dimension: u32,
    health: Health,
    settings: Settings,
}

/// Whether a device still works.
///
/// cagents: wgpu ends the application on an error nobody handles, so running
/// out of video memory or a driver reset closed every window. The errors are
/// noted here instead, and presenting then answers
/// [`compositor::SurfaceError::DeviceLost`], for which the shell starts over
/// with another device.
#[derive(Debug, Clone, Default)]
struct Health(Arc<AtomicBool>);

impl Health {
    /// Follows `device` from now on.
    fn of(device: &wgpu::Device) -> Self {
        let health = Self::default();

        // wgpu may hold its locks as it calls these, so they only take note.
        device.on_uncaptured_error(Arc::new({
            let health = health.clone();
            move |error: wgpu::Error| health.lose(&error.to_string())
        }));
        device.set_device_lost_callback({
            let health = health.clone();
            move |_reason, message| health.lose(&message)
        });

        health
    }

    fn is_lost(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Notes that the device can no longer be used. Whatever fails after the
    /// first error follows from it, so only the first is logged.
    fn lose(&self, reason: &str) {
        if !self.0.swap(true, Ordering::AcqRel) {
            log::error!("The graphics device was lost: {reason}");
        }
    }

    /// Runs `work`, which uses the device. wgpu can't report every failure:
    /// memory it could not map panics where it is written to. Returns `None`
    /// if that happened.
    fn guard<T>(&self, work: impl FnOnce() -> T) -> Option<T> {
        // Nothing `work` touched is used again: the device is lost, and its
        // renderers with it. Only the fonts outlive them.
        let done = catch_unwind(AssertUnwindSafe(work)).ok();

        if done.is_none() {
            self.lose("a panic while using it");
            graphics::text::font_system().clear_poison();
        }

        done
    }
}

/// A compositor error.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    /// The surface creation failed.
    #[error("the surface creation failed: {0}")]
    SurfaceCreationFailed(#[from] wgpu::CreateSurfaceError),
    /// The surface is not compatible.
    #[error("the surface is not compatible")]
    IncompatibleSurface,
    /// No adapter was found for the options requested.
    #[error("no adapter was found for the options requested: {0:?}")]
    NoAdapterFound(String),
    /// No device request succeeded.
    #[error("no device request succeeded: {0:?}")]
    RequestDeviceFailed(Vec<(wgpu::Limits, wgpu::RequestDeviceError)>),
    /// The device failed before anything was drawn with it.
    #[error("the graphics device was lost while it was set up")]
    DeviceLost,
}

impl From<Error> for graphics::Error {
    fn from(error: Error) -> Self {
        Self::GraphicsAdapterNotFound {
            backend: "wgpu",
            reason: error::Reason::RequestFailed(error.to_string()),
        }
    }
}

/// Variables with which the user picks Vulkan drivers.
#[cfg(wayland_platform)]
const DRIVER_CHOICES: [&str; 4] = [
    "VK_LOADER_DRIVERS_SELECT",
    "VK_DRIVER_FILES",
    "VK_ICD_FILENAMES",
    "VK_ADD_DRIVER_FILES",
];

/// The manifests of the Vulkan drivers for a PCI vendor's devices, as the
/// loader's `VK_LOADER_DRIVERS_SELECT` takes them.
#[cfg(wayland_platform)]
fn vulkan_drivers(vendor: u32) -> Option<&'static str> {
    match vendor {
        // RADV, then AMDVLK and AMD's proprietary driver.
        0x1002 => Some("radeon*,amd*"),
        // ANV, and HASVK for older hardware.
        0x8086 => Some("intel*"),
        _ => None,
    }
}

impl Compositor {
    /// Requests a new [`Compositor`] with the given [`Settings`].
    ///
    /// Returns `None` if no compatible graphics adapter could be found.
    pub async fn request<W: compositor::Window + Clone>(
        settings: Settings,
        compatible_window: Option<W>,
        shell: Shell,
    ) -> Result<Self, Error> {
        #[cfg(wayland_platform)]
        let ids = compatible_window.as_ref().and_then(|window| {
            get_wayland_device_ids(window)
                .or_else(|| get_x11_device_ids(window))
        });

        // Unless the user asked for another GPU, only the driver of the device
        // the compositor displays with is of use. Loading every installed one
        // takes a few hundred milliseconds and keeps their libraries mapped,
        // and NVIDIA's might power on the GPU in hybrid setups, causing severe
        // delays. If the driver finds no matching adapter, the fallback below
        // makes a second instance with every driver.
        //
        // Only the first request chooses, though. A later one replaces a lost
        // device, when other threads run whose C code may read the
        // environment as it changes. Loading every driver then costs time.
        static REQUESTED: AtomicBool = AtomicBool::new(false);
        let chooses_drivers = !REQUESTED.swap(true, Ordering::Relaxed);
        #[cfg(wayland_platform)]
        let mut selected_drivers = false;
        #[cfg(wayland_platform)]
        if chooses_drivers
            && std::env::var_os("__NV_PRIME_RENDER_OFFLOAD")
                .is_none_or(|var| var == "0")
            && std::env::var_os("WGPU_ADAPTER_NAME").is_none()
            && std::env::var("WGPU_POWER_PREF").as_deref() != Ok("high")
        {
            if !matches!(ids, Some((0x10de, _))) {
                unsafe {
                    std::env::set_var("VK_LOADER_DRIVERS_DISABLE", "nvidia*");
                }
            }
            if let Some(drivers) =
                ids.and_then(|(vendor, _)| vulkan_drivers(u32::from(vendor)))
                && DRIVER_CHOICES
                    .iter()
                    .all(|name| std::env::var_os(name).is_none())
            {
                unsafe {
                    std::env::set_var("VK_LOADER_DRIVERS_SELECT", drivers);
                }
                selected_drivers = true;
            }
        }

        // XXX: try getting non-gl adapter first
        // Otherwise it will panic when it drops the available adapters!
        let non_gl_backends = settings.backends.difference(Backends::GL);
        // only load the instance after setting environment variables, this initializes the vulkan loader
        let mut instance = wgpu::util::new_instance_with_webgpu_detection(
            &wgpu::InstanceDescriptor {
                backends: non_gl_backends,
                flags: if cfg!(feature = "strict-assertions") {
                    wgpu::InstanceFlags::debugging()
                } else {
                    wgpu::InstanceFlags::empty()
                },
                ..Default::default()
            },
        )
        .await;

        log::info!("{settings:#?}");

        if chooses_drivers {
            unsafe {
                std::env::remove_var("VK_LOADER_DRIVERS_DISABLE");
            }
        }
        #[cfg(wayland_platform)]
        if selected_drivers {
            unsafe {
                std::env::remove_var("VK_LOADER_DRIVERS_SELECT");
            }
        }

        // #[cfg(not(target_arch = "wasm32"))]
        // if log::max_level() >= log::LevelFilter::Info {
        //     let available_adapters: Vec<_> = instance
        //         .enumerate_adapters(settings.backends)
        //         .await
        //         .iter()
        //         .map(wgpu::Adapter::get_info)
        //         .collect();
        //     log::info!("Available adapters: {available_adapters:#?}");
        // }

        #[allow(unsafe_code)]
        let mut compatible_surface = compatible_window
            .clone()
            .and_then(|window| create_surface(&instance, window));

        let mut adapter_options = wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::from_env()
                .unwrap_or(wgpu::PowerPreference::HighPerformance),
            compatible_surface: compatible_surface.as_ref(),
            force_fallback_adapter: false,
        };
        let mut adapter = None;
        #[cfg_attr(not(unix), allow(dead_code))]
        if std::env::var_os("WGPU_ADAPTER_NAME").is_none() {
            #[cfg(wayland_platform)]
            if let Some((vendor_id, device_id)) = ids {
                adapter = instance
                    .enumerate_adapters(settings.backends)
                    .await
                    .into_iter()
                    .filter(|adapter| {
                        let info = adapter.get_info();
                        info.device == device_id as u32
                            && info.vendor == vendor_id as u32
                    })
                    .find(|adapter| {
                        if let Some(surface) = compatible_surface.as_ref() {
                            adapter.is_surface_supported(surface)
                        } else {
                            true
                        }
                    });
            }
        } else if let Ok(name) = std::env::var("WGPU_ADAPTER_NAME") {
            adapter = instance
                .enumerate_adapters(settings.backends)
                .await
                .into_iter()
                .filter(|adapter| {
                    let info = adapter.get_info();
                    info.name == name
                })
                .find(|adapter| {
                    if let Some(surface) = compatible_surface.as_ref() {
                        adapter.is_surface_supported(surface)
                    } else {
                        true
                    }
                });
        } else {
            adapter = instance.request_adapter(&adapter_options).await.ok();
        }

        let adapter = match adapter {
            Some(adapter) => adapter,
            None => {
                // fall back to allowing GL backend if enabled
                instance = wgpu::util::new_instance_with_webgpu_detection(
                    &wgpu::InstanceDescriptor {
                        backends: settings.backends,
                        flags: if cfg!(feature = "strict-assertions") {
                            wgpu::InstanceFlags::debugging()
                        } else {
                            wgpu::InstanceFlags::empty()
                        },
                        ..Default::default()
                    },
                )
                .await;
                compatible_surface = compatible_window
                    .and_then(|window| create_surface(&instance, window));
                adapter_options = wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::from_env()
                        .unwrap_or(wgpu::PowerPreference::HighPerformance),
                    compatible_surface: compatible_surface.as_ref(),
                    force_fallback_adapter: false,
                };
                instance.request_adapter(&adapter_options).await.map_err(
                    |_| Error::NoAdapterFound(format!("{:?}", adapter_options)),
                )?
            }
        };
        log::info!("Selected: {:#?}", adapter.get_info());

        let (format, (alpha_mode, opaque_supported)) = compatible_surface
            .as_ref()
            .and_then(|surface: &wgpu::Surface<'_>| {
                let capabilities = surface.get_capabilities(&adapter);

                let formats = capabilities.formats.iter().copied();

                log::info!("Available formats: {formats:#?}");

                const BLACKLIST: &[wgpu::TextureFormat] = &[
                    wgpu::TextureFormat::Rgb10a2Unorm,
                    wgpu::TextureFormat::Rgb10a2Uint,
                ];

                let mut formats = formats.filter(|format| {
                    format.required_features() == wgpu::Features::empty()
                        && !BLACKLIST.contains(format)
                });

                let format = if color::GAMMA_CORRECTION {
                    formats.find(wgpu::TextureFormat::is_srgb)
                } else {
                    formats.find(|format| !wgpu::TextureFormat::is_srgb(format))
                };

                let format = format.or_else(|| {
                    log::warn!("No format found!");

                    capabilities.formats.first().copied()
                });

                let alpha_modes = capabilities.alpha_modes;

                log::info!("Available alpha modes: {alpha_modes:#?}");

                let preferred_alpha = if alpha_modes
                    .contains(&wgpu::CompositeAlphaMode::PostMultiplied)
                {
                    wgpu::CompositeAlphaMode::PostMultiplied
                } else if alpha_modes
                    .contains(&wgpu::CompositeAlphaMode::PreMultiplied)
                {
                    wgpu::CompositeAlphaMode::PreMultiplied
                } else {
                    wgpu::CompositeAlphaMode::Auto
                };
                let opaque_supported =
                    alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque);

                format.zip(Some((preferred_alpha, opaque_supported)))
            })
            .ok_or(Error::IncompatibleSurface)?;

        log::info!(
            "Selected format: {format:?} with alpha mode: {alpha_mode:?}"
        );

        #[cfg(target_arch = "wasm32")]
        let limits = [wgpu::Limits::downlevel_webgl2_defaults()
            .using_resolution(adapter.limits())];

        #[cfg(not(target_arch = "wasm32"))]
        let limits =
            [wgpu::Limits::default(), wgpu::Limits::downlevel_defaults()];

        let limits = limits.into_iter().map(|limits| wgpu::Limits {
            max_bind_groups: 2,
            max_non_sampler_bindings: 2048,
            // cagents: a window across several monitors can be wider than
            // the 8192 pixels asked for by default.
            max_texture_dimension_2d: adapter.limits().max_texture_dimension_2d,
            ..limits
        });

        // Request SHADER_F16 only if the adapter supports it (e.g., not available in WebGL2)
        let required_features =
            if adapter.features().contains(wgpu::Features::SHADER_F16) {
                wgpu::Features::SHADER_F16
            } else {
                wgpu::Features::empty()
            };

        let mut errors = Vec::new();

        for required_limits in limits {
            let result = adapter
                .request_device(&wgpu::DeviceDescriptor {
                    label: Some(
                        "iced_wgpu::window::compositor device descriptor",
                    ),
                    required_features,
                    required_limits: required_limits.clone(),
                    memory_hints: wgpu::MemoryHints::MemoryUsage,
                    trace: wgpu::Trace::Off,
                    experimental_features: wgpu::ExperimentalFeatures::disabled(
                    ),
                })
                .await;

            match result {
                Ok((device, queue)) => {
                    let max_dimension =
                        device.limits().max_texture_dimension_2d;
                    let health = Health::of(&device);
                    let engine = health.guard(|| {
                        Engine::new(
                            &adapter,
                            device,
                            queue,
                            format,
                            settings.antialiasing,
                            shell,
                        )
                    });
                    let Some(engine) = engine.filter(|_| !health.is_lost())
                    else {
                        return Err(Error::DeviceLost);
                    };

                    return Ok(Compositor {
                        instance,
                        adapter,
                        format,
                        alpha_mode,
                        opaque_supported,
                        engine,
                        max_dimension,
                        health,
                        settings,
                    });
                }
                Err(error) => {
                    errors.push((required_limits, error));
                }
            }
        }

        Err(Error::RequestDeviceFailed(errors))
    }
}

/// Creates a surface to choose an adapter with, if the platform can.
fn create_surface<W: compositor::Window>(
    instance: &wgpu::Instance,
    window: W,
) -> Option<wgpu::Surface<'static>> {
    // Some platforms panic where others report an error.
    catch_unwind(AssertUnwindSafe(|| instance.create_surface(window)))
        .ok()?
        .ok()
}

/// Creates a [`Compositor`] with the given [`Settings`] and window.
pub async fn new<W: compositor::Window + Clone>(
    settings: Settings,
    compatible_window: W,
    shell: Shell,
) -> Result<Compositor, Error> {
    Compositor::request(settings, Some(compatible_window), shell).await
}

/// A window's surface and how it is composited with what lies beneath it.
///
/// cagents: a window that draws no transparency presents an opaque surface.
/// On macOS a non-opaque `CAMetalLayer` makes WindowServer blend the whole
/// window with whatever is behind it on every frame; an opaque one is copied.
/// Elsewhere every surface keeps the compositor's alpha mode, which leaves
/// Wayland and X11 windows free to draw rounded corners and shadows.
pub struct Surface {
    /// `None` when the platform refused to make one.
    raw: Option<wgpu::Surface<'static>>,
    alpha_mode: wgpu::CompositeAlphaMode,
}

/// Whether the platform will show none of what lies beneath `window`.
///
/// AppKit windows are opaque unless they were created transparent: winit
/// calls `setOpaque(false)` only then. Elsewhere this is unknown, so `false`.
#[cfg(target_os = "macos")]
fn window_is_opaque(window: &impl compositor::Window) -> bool {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSView;
    use wgpu::rwh::RawWindowHandle;

    // AppKit may only be asked from the main thread, where iced-winit
    // creates its windows' surfaces.
    if MainThreadMarker::new().is_none() {
        log::debug!("keeping the compositor alpha mode: surface created off the main thread");
        return false;
    }
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return false;
    };
    // SAFETY: the handle names the window's live content view, which the
    // borrowed `window` keeps alive for this call, on the main thread.
    let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };

    view.window().is_some_and(|window| window.isOpaque())
}

#[cfg(not(target_os = "macos"))]
fn window_is_opaque(_window: &impl compositor::Window) -> bool {
    false
}

/// Gives back a frame of a lost device. Dropping it would panic, as its
/// surface would later for still holding it.
fn release(frame: wgpu::SurfaceTexture) {
    frame.texture.destroy();
    frame.present();
}

/// Ends `device`. It reports its loss as it does after a driver reset, though
/// only once it is polled.
fn destroy(device: &wgpu::Device) {
    device.destroy();
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
}

/// Presents the given primitives with the given [`Compositor`].
fn present(
    renderer: &mut Renderer,
    surface: &wgpu::Surface<'static>,
    health: &Health,
    viewport: &Viewport,
    background_color: Color,
    on_pre_present: impl FnOnce(),
) -> Result<(), compositor::SurfaceError> {
    let acquired = health.guard(|| surface.get_current_texture());
    graphics::present::lap(graphics::present::Stage::Acquire);
    let acquired = match acquired {
        Some(acquired) if !health.is_lost() => acquired,
        lost => {
            if let Some(Ok(frame)) = lost {
                release(frame);
            }
            return Err(compositor::SurfaceError::DeviceLost);
        }
    };
    match acquired {
        Ok(frame) => {
            if frame.texture.width() != viewport.physical_width()
                || frame.texture.height() != viewport.physical_height()
            {
                return Err(compositor::SurfaceError::Outdated);
            }

            let suboptimal = frame.suboptimal;

            // The frame stays outside, so that it is released if this panics.
            let _submission = health.guard(|| {
                let view = &frame
                    .texture
                    .create_view(&wgpu::TextureViewDescriptor::default());

                renderer.present(
                    Some(background_color),
                    frame.texture.format(),
                    view,
                    viewport,
                )
            });

            if health.is_lost() {
                release(frame);
                return Err(compositor::SurfaceError::DeviceLost);
            }

            // Present the frame
            on_pre_present();
            frame.present();
            graphics::present::lap(graphics::present::Stage::Swap);

            if health.is_lost() {
                return Err(compositor::SurfaceError::DeviceLost);
            }

            if suboptimal {
                return Err(compositor::SurfaceError::Outdated);
            }

            Ok(())
        }
        Err(error) => match error {
            wgpu::SurfaceError::Timeout => {
                Err(compositor::SurfaceError::Timeout)
            }
            wgpu::SurfaceError::Outdated => {
                Err(compositor::SurfaceError::Outdated)
            }
            wgpu::SurfaceError::Lost => Err(compositor::SurfaceError::Lost),
            wgpu::SurfaceError::OutOfMemory => {
                Err(compositor::SurfaceError::OutOfMemory)
            }
            wgpu::SurfaceError::Other => Err(compositor::SurfaceError::Other),
        },
    }
}

impl graphics::Compositor for Compositor {
    type Renderer = Renderer;
    type Surface = Surface;

    async fn with_backend(
        settings: graphics::Settings,
        _display: impl compositor::Display,
        compatible_window: impl compositor::Window + Clone,
        shell: Shell,
        backend: Option<&str>,
    ) -> Result<Self, graphics::Error> {
        match backend {
            None | Some("wgpu") => {
                let mut settings = Settings::from(settings);

                if let Some(backends) = wgpu::Backends::from_env() {
                    settings.backends = backends;
                }

                if let Some(present_mode) = settings::present_mode_from_env() {
                    settings.present_mode = present_mode;
                }

                Ok(new(settings, compatible_window, shell).await?)
            }
            Some(backend) => Err(graphics::Error::GraphicsAdapterNotFound {
                backend: "wgpu",
                reason: error::Reason::DidNotMatch {
                    preferred_backend: backend.to_owned(),
                },
            }),
        }
    }

    fn create_renderer(&self) -> Self::Renderer {
        Renderer::new(
            self.engine.clone(),
            self.settings.default_font,
            self.settings.default_text_size,
        )
    }

    fn create_surface<W: compositor::Window>(
        &mut self,
        window: W,
        width: u32,
        height: u32,
    ) -> Self::Surface {
        let alpha_mode = if self.opaque_supported && window_is_opaque(&window)
        {
            wgpu::CompositeAlphaMode::Opaque
        } else {
            self.alpha_mode
        };
        // Some platforms panic where others report an error.
        let raw =
            match self.health.guard(|| self.instance.create_surface(window)) {
                Some(Ok(raw)) => Some(raw),
                Some(Err(error)) => {
                    self.health.lose(&error.to_string());
                    None
                }
                None => None,
            };
        let mut surface = Surface { raw, alpha_mode };

        if width > 0 && height > 0 {
            self.configure_surface(&mut surface, width, height);
        }

        surface
    }

    fn configure_surface(
        &mut self,
        surface: &mut Self::Surface,
        width: u32,
        height: u32,
    ) {
        let Some(raw) = &surface.raw else {
            return;
        };

        // cagents: the device refuses a larger surface.
        let Size { width, height } = Viewport::size_within(
            Size::new(width, height),
            self.max_dimension,
        );
        raw.configure(
            &self.engine.device,
            &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format: self.format,
                present_mode: self.settings.present_mode,
                width,
                height,
                alpha_mode: surface.alpha_mode,
                view_formats: vec![],
                desired_maximum_frame_latency: 1,
            },
        );
    }

    fn information(&self) -> compositor::Information {
        let information = self.adapter.get_info();

        compositor::Information {
            adapter: information.name,
            backend: format!("{:?}", information.backend),
        }
    }

    fn present(
        &mut self,
        renderer: &mut Self::Renderer,
        surface: &mut Self::Surface,
        viewport: &Viewport,
        background_color: Color,
        on_pre_present: impl FnOnce(),
    ) -> Result<(), compositor::SurfaceError> {
        let Some(raw) = &surface.raw else {
            return Err(compositor::SurfaceError::DeviceLost);
        };
        if compositor::take_requested_device_loss() {
            destroy(&self.engine.device);
        }
        if self.health.is_lost() {
            return Err(compositor::SurfaceError::DeviceLost);
        }

        let within = viewport.within(self.max_dimension);
        present(
            renderer,
            raw,
            &self.health,
            within.as_ref().unwrap_or(viewport),
            background_color,
            on_pre_present,
        )
    }

    fn screenshot(
        &mut self,
        renderer: &mut Self::Renderer,
        viewport: &Viewport,
        background_color: Color,
    ) -> Vec<u8> {
        screenshot(renderer, &self.health, viewport, background_color)
    }
}

/// The pixels `renderer` draws, all transparent if its device is lost.
fn screenshot(
    renderer: &mut Renderer,
    health: &Health,
    viewport: &Viewport,
    background_color: Color,
) -> Vec<u8> {
    let drawn = if health.is_lost() {
        None
    } else {
        health.guard(|| renderer.screenshot(viewport, background_color))
    };

    drawn.unwrap_or_else(|| {
        let size = viewport.physical_size();
        vec![0; size.width as usize * size.height as usize * 4]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Font, Pixels, Rectangle, Renderer as _};

    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    /// Native wgpu resolves its futures when they are first polled.
    fn ready<T>(future: impl Future<Output = T>) -> T {
        let mut future = pin!(future);
        let mut context = Context::from_waker(Waker::noop());

        loop {
            if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
                return value;
            }
        }
    }

    fn device() -> Option<(wgpu::Adapter, wgpu::Device, wgpu::Queue)> {
        ready(async {
            let instance =
                wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions::default())
                .await
                .ok()?;
            let (device, queue) = adapter
                .request_device(&wgpu::DeviceDescriptor::default())
                .await
                .ok()?;

            Some((adapter, device, queue))
        })
    }

    fn too_large(device: &wgpu::Device) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: device.limits().max_buffer_size + 4,
            usage: wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: true,
        })
    }

    #[test]
    fn what_a_device_refuses_ends_the_device_and_not_the_application() {
        let _gpu = crate::gpu_test();
        let Some((_adapter, device, _queue)) = device() else {
            eprintln!("skipped: no wgpu adapter");
            return;
        };
        let health = Health::of(&device);
        assert!(!health.is_lost());

        let buffer = too_large(&device);
        assert!(health.is_lost());

        // As text and quads are uploaded: this panics whatever handles errors.
        assert!(
            health
                .guard(|| buffer.slice(..).get_mapped_range_mut()[0] = 1)
                .is_none()
        );
    }

    #[test]
    fn a_device_destroyed_on_purpose_is_lost() {
        let _gpu = crate::gpu_test();
        let Some((_adapter, device, _queue)) = device() else {
            eprintln!("skipped: no wgpu adapter");
            return;
        };
        let health = Health::of(&device);

        destroy(&device);
        assert!(health.is_lost());
    }

    #[test]
    fn a_panic_while_shaping_text_leaves_the_fonts_usable() {
        let _gpu = crate::gpu_test();
        let Some((_adapter, device, _queue)) = device() else {
            eprintln!("skipped: no wgpu adapter");
            return;
        };
        let health = Health::of(&device);

        let drawn: Option<()> = health.guard(|| {
            let _fonts = graphics::text::font_system().write();
            panic!("out of memory");
        });

        assert!(drawn.is_none());
        assert!(health.is_lost());
        assert!(graphics::text::font_system().write().is_ok());
    }

    #[test]
    fn a_screenshot_of_a_lost_device_is_blank() {
        let _gpu = crate::gpu_test();
        let Some((adapter, device, queue)) = device() else {
            eprintln!("skipped: no wgpu adapter");
            return;
        };
        let health = Health::of(&device);
        let engine = Engine::new(
            &adapter,
            device.clone(),
            queue,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            None,
            Shell::headless(),
        );
        let mut renderer = Renderer::new(engine, Font::DEFAULT, Pixels(16.0));
        let viewport = Viewport::with_physical_size(Size::new(8, 8), 1.0);
        renderer.reset(Rectangle::with_size(Size::new(8.0, 8.0)));

        let lit = screenshot(&mut renderer, &health, &viewport, Color::WHITE);
        assert!(lit.iter().all(|byte| *byte == 255));

        device.destroy();

        let dark = screenshot(&mut renderer, &health, &viewport, Color::WHITE);
        assert_eq!(dark, vec![0; 8 * 8 * 4]);
        assert!(health.is_lost());
    }
}
