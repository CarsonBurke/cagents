//! A windowing shell for Iced, on top of [`winit`].
//!
//! ![The native path of the Iced ecosystem](https://github.com/iced-rs/iced/blob/0525d76ff94e828b7b21634fa94a747022001c83/docs/graphs/native.png?raw=true)
//!
//! `iced_winit` offers some convenient abstractions on top of [`iced_runtime`]
//! to quickstart development when using [`winit`].
//!
//! It exposes a renderer-agnostic [`Program`] trait that can be implemented
//! and then run with a simple call. The use of this trait is optional.
//!
//! Additionally, a [`conversion`] module is available for users that decide to
//! implement a custom event loop.
//!
//! [`iced_runtime`]: https://github.com/iced-rs/iced/tree/0.14/runtime
//! [`winit`]: https://github.com/rust-windowing/winit
//! [`conversion`]: crate::conversion
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/iced-rs/iced/9ab6923e943f784985e9ef9ca28b10278297225d/docs/logo.svg"
)]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[path = "application/drag_resize.rs"]
mod drag_resize;

use dnd::DndSurface;
pub use iced_debug as debug;
pub use iced_program as program;
pub use program::core;
pub use program::graphics;
pub use program::runtime;
pub use runtime::futures;
use window_clipboard::mime::ClipboardStoreData;
pub use winit;
use winit::event::WindowEvent;
use winit::raw_window_handle::HasWindowHandle;

#[cfg(feature = "a11y")]
pub mod a11y;
pub mod clipboard;
pub mod conversion;
pub mod dnd_cache;
pub mod frame_pacing;
pub mod handoff;
pub mod input_hold;
pub mod option_key;
pub mod platform_specific;
pub mod recovery;
pub mod visibility;

mod error;
mod proxy;
mod window;
mod x11_visibility;

pub use clipboard::Clipboard;
pub use error::Error;
pub use proxy::Proxy;
use winit::dpi::PhysicalPosition;
use winit::dpi::PhysicalSize;

use crate::core::mouse;
use crate::core::renderer;
use crate::core::theme;
use crate::core::time::Instant;
use crate::core::widget::operation;
use crate::core::{Point, Size};
use crate::futures::futures::channel::mpsc;
use crate::futures::futures::channel::oneshot;
use crate::futures::futures::task;
use crate::futures::futures::{Future, StreamExt};
use crate::futures::subscription;
use crate::futures::{Executor, Runtime};
use crate::graphics::{Compositor, Shell, compositor};
use crate::runtime::image;
use crate::runtime::system;
use crate::runtime::user_interface::{self, UserInterface};
use crate::runtime::{Action, Task};

use program::Program;
use window::WindowManager;

use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::mem::ManuallyDrop;
use std::slice;
use std::sync::Arc;

/// Runs a [`Program`] with the provided settings.
pub fn run<P>(program: P) -> Result<(), Error>
where
    P: Program + 'static,
    P::Theme: theme::Base,
{
    use winit::event_loop::EventLoop;

    let boot_span = debug::boot();
    let settings = program.settings();
    let window_settings = program.window();

    let mut event_loop = EventLoop::builder();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS as _;
        event_loop.with_activate_ignoring_other_apps(
            !runtime::window::opens_in_background(),
        );
    }
    let event_loop = event_loop.build().expect("Create event loop");

    #[cfg(wayland_platform)]
    let is_wayland =
        winit::platform::wayland::EventLoopExtWayland::is_wayland(&event_loop);
    #[cfg(not(wayland_platform))]
    let is_wayland = false;

    // TODO this is new..
    let graphics_settings = settings.clone().into();
    let display_handle = event_loop.owned_display_handle();
    let is_x11 = matches!(
        winit::raw_window_handle::HasDisplayHandle::display_handle(
            &display_handle
        )
        .map(|handle| handle.as_raw()),
        Ok(
            winit::raw_window_handle::RawDisplayHandle::Xlib(_)
                | winit::raw_window_handle::RawDisplayHandle::Xcb(_)
        )
    );
    platform_specific::set_x11(is_x11);

    let (event_sender, event_receiver) = mpsc::unbounded();
    let (proxy, worker): (Proxy<<P as Program>::Message>, _) =
        Proxy::new(event_loop.create_proxy(), event_sender.clone());

    #[cfg(feature = "debug")]
    {
        let proxy = proxy.clone();

        debug::on_hotpatch(move || {
            proxy.send_action(Action::Reload);
        });
    }

    let mut runtime = {
        let executor =
            P::Executor::new().map_err(Error::ExecutorCreationFailed)?;
        executor.spawn(worker);

        Runtime::new(executor, proxy.clone())
    };

    let (program, task) = runtime.enter(|| program::Instance::new(program));
    let is_daemon = settings.is_daemon || window_settings.is_none();

    let task = if let Some(window_settings) = window_settings {
        let mut task = Some(task);

        let open = iced_runtime::task::oneshot(|channel| {
            iced_runtime::Action::Window(iced_runtime::window::Action::Open(
                window::Id::RESERVED,
                window_settings,
                channel,
            ))
        });

        open.then(move |_| task.take().unwrap_or_else(Task::none))
    } else {
        task
    };

    if let Some(stream) = runtime::task::into_stream(task) {
        runtime.run(stream);
    }

    runtime.track(subscription::into_recipes(
        runtime.enter(|| program.subscription().map(Action::Output)),
    ));

    let (boot_sender, boot_receiver) = oneshot::channel();
    let (control_sender, control_receiver) = mpsc::unbounded();
    let (system_theme_sender, system_theme_receiver) = oneshot::channel();

    let instance = Box::pin(run_instance::<P>(
        runtime,
        program,
        proxy.clone(),
        boot_receiver,
        event_receiver,
        control_sender.clone(),
        display_handle,
        is_daemon,
        is_wayland,
        settings.request_resize_events,
        graphics_settings,
        settings.fonts.clone(),
        system_theme_receiver,
    ));

    let context = task::Context::from_waker(task::noop_waker_ref());

    struct BootConfig {
        sender: oneshot::Sender<()>,
        fonts: Vec<Cow<'static, [u8]>>,
        graphics_settings: graphics::Settings,
        is_wayland: bool,
    }
    struct Runner<Message: 'static, F> {
        /// The application, until it completes: an `async fn` must not be
        /// polled again, and events, including those `process_event`
        /// delivers to itself while polling, can still arrive between its
        /// end and the event loop's.
        instance: Option<std::pin::Pin<Box<F>>>,
        context: task::Context<'static>,
        id: Option<String>,
        boot: Option<BootConfig>,
        sender: mpsc::UnboundedSender<Event<Message>>,
        receiver: mpsc::UnboundedReceiver<Control>,
        error: Option<Error>,
        system_theme: Option<oneshot::Sender<theme::Mode>>,
        control_sender: mpsc::UnboundedSender<Control>,
        #[cfg(feature = "a11y")]
        accessibility_proxy: winit::event_loop::EventLoopProxy,

        #[cfg(feature = "a11y")]
        adapters: std::collections::HashMap<
            window::Id,
            (
                u64,
                Arc<dyn winit::window::Window>,
                iced_accessibility::accesskit_winit::Adapter,
            ),
        >,
        #[cfg(feature = "a11y")]
        host_focus: crate::a11y::HostFocus,

        #[cfg(target_arch = "wasm32")]
        is_booted: std::rc::Rc<std::cell::RefCell<bool>>,
        #[cfg(target_arch = "wasm32")]
        canvas: Option<web_sys::HtmlCanvasElement>,
    }

    let runner = Runner {
        instance: Some(instance),
        context,
        boot: Some(BootConfig {
            sender: boot_sender,
            fonts: settings.fonts,
            graphics_settings,
            is_wayland,
        }),
        id: settings.id,
        sender: event_sender,
        receiver: control_receiver,
        control_sender: control_sender.clone(),
        #[cfg(feature = "a11y")]
        accessibility_proxy: proxy.raw.clone(),
        error: None,
        system_theme: Some(system_theme_sender),

        #[cfg(feature = "a11y")]
        adapters: Default::default(),
        #[cfg(feature = "a11y")]
        host_focus: Default::default(),

        #[cfg(target_arch = "wasm32")]
        canvas: None,
    };

    boot_span.finish();

    impl<Message, F> winit::application::ApplicationHandler for Runner<Message, F>
    where
        F: Future<Output = ()>,
    {
        fn proxy_wake_up(
            &mut self,
            event_loop: &dyn winit::event_loop::ActiveEventLoop,
        ) {
            self.process_event(event_loop, None);
        }

        fn new_events(
            &mut self,
            event_loop: &dyn winit::event_loop::ActiveEventLoop,
            cause: winit::event::StartCause,
        ) {
            if self.boot.is_some() {
                return;
            }
            self.process_event(event_loop, Some(Event::NewEvents(cause)));
        }

        fn window_event(
            &mut self,
            event_loop: &dyn winit::event_loop::ActiveEventLoop,
            window_id: winit::window::WindowId,
            event: winit::event::WindowEvent,
        ) {
            let arrived_at = if matches!(
                event,
                WindowEvent::KeyboardInput {
                    event: winit::event::KeyEvent {
                        state: winit::event::ElementState::Pressed,
                        repeat: false,
                        ..
                    },
                    is_synthetic: false,
                    ..
                }
            ) {
                runtime::frame::timestamp()
            } else {
                None
            };

            #[cfg(feature = "a11y")]
            if let Some((&id, (_, window, adapter))) = self
                .adapters
                .iter_mut()
                .find(|(_, (_, window, _))| window.id() == window_id)
            {
                // Whether the window tells the reader it is focused also
                // depends on its popups: see `a11y::HostFocus`.
                if let WindowEvent::Focused(focused) = event {
                    self.host_focus.keyboard(id, focused);
                    self.tell_host_focus();
                } else {
                    adapter.process_event(window.as_ref(), &event);
                }
            }

            #[cfg(target_os = "windows")]
            let is_move_or_resize = matches!(
                event,
                winit::event::WindowEvent::SurfaceResized(_)
                    | winit::event::WindowEvent::Moved(_)
            );

            #[cfg(wayland_platform)]
            {
                if matches!(event, WindowEvent::RedrawRequested) {
                    for id in
                        crate::subsurface_widget::subsurface_ids(window_id)
                    {
                        _ = self.sender.start_send(Event::Winit(
                            id,
                            WindowEvent::RedrawRequested,
                            None,
                        ));
                    }
                } else if matches!(event, WindowEvent::CloseRequested) {
                    for id in
                        crate::subsurface_widget::subsurface_ids(window_id)
                    {
                        _ = self.sender.start_send(Event::Winit(
                            id,
                            WindowEvent::CloseRequested,
                            None,
                        ));
                    }
                }
            }

            self.process_event(
                event_loop,
                Some(Event::Winit(window_id, event, arrived_at)),
            );

            // TODO: Remove when unnecessary
            // On Windows, we emulate an `AboutToWait` event after every `Resized` event
            // since the event loop does not resume during resize interaction.
            // More details: https://github.com/rust-windowing/winit/issues/3272
            #[cfg(target_os = "windows")]
            {
                if is_move_or_resize {
                    // self.process_event(
                    //     event_loop,
                    //     Some(Event::EventLoopAwakened(
                    //         winit::Event::AboutToWait,
                    //     )),
                    // );
                }
            }
        }

        fn about_to_wait(
            &mut self,
            event_loop: &dyn winit::event_loop::ActiveEventLoop,
        ) {
            self.process_event(event_loop, Some(Event::AboutToWait));
        }

        fn can_create_surfaces(
            &mut self,
            event_loop: &dyn winit::event_loop::ActiveEventLoop,
        ) {
            // create initial window
            let Some(BootConfig {
                sender,
                fonts,
                graphics_settings,
                is_wayland,
            }) = self.boot.take()
            else {
                return;
            };

            let finish_boot = async move {
                sender.send(()).ok().expect("Send boot event");
                Ok::<_, graphics::Error>(())
            };

            #[cfg(not(target_arch = "wasm32"))]
            if let Err(error) =
                crate::futures::futures::executor::block_on(finish_boot)
            {
                self.error = Some(Error::GraphicsCreationFailed(error));
                event_loop.exit();
            }

            #[cfg(target_arch = "wasm32")]
            {
                let is_booted = self.is_booted.clone();

                wasm_bindgen_futures::spawn_local(async move {
                    finish_boot.await.expect("Finish boot!");

                    *is_booted.borrow_mut() = true;
                });

                event_loop
                    .set_control_flow(winit::event_loop::ControlFlow::Poll);
            }
        }
    }

    impl<Message, F> Runner<Message, F>
    where
        F: Future<Output = ()>,
    {
        fn process_event(
            &mut self,
            event_loop: &dyn winit::event_loop::ActiveEventLoop,
            event: Option<Event<Message>>,
        ) {
            if self.instance.is_none() || event_loop.exiting() {
                return;
            }

            if let Some(event) = event {
                self.sender.start_send(event).expect("Send event");
            }
            loop {
                // A nested call may have completed the instance.
                let Some(instance) = self.instance.as_mut() else {
                    break;
                };
                let poll = instance.as_mut().poll(&mut self.context);

                match poll {
                    task::Poll::Pending => match self.receiver.try_next() {
                        Ok(Some(control)) => match control {
                            Control::ChangeFlow(flow) => {
                                if let Some(flow) = merged_control_flow(
                                    event_loop.control_flow(),
                                    flow,
                                    Instant::now(),
                                ) {
                                    event_loop.set_control_flow(flow);
                                }
                            }
                            Control::CreateWindow {
                                id,
                                mut settings,
                                title,
                                scale_factor,
                                monitor,
                                on_open,
                            } => {
                                // A Wayland compositor places a window itself, and
                                // tells it how large it can be.
                                #[cfg(target_os = "linux")]
                                let places_itself = !winit::platform::wayland::ActiveEventLoopExtWayland::is_wayland(event_loop);
                                #[cfg(not(target_os = "linux"))]
                                let places_itself = true;
                                if places_itself {
                                    let monitors: Vec<_> = event_loop
                                        .primary_monitor()
                                        .into_iter()
                                        .chain(event_loop.available_monitors())
                                        .collect();
                                    // On X11 a place in logical pixels means
                                    // nothing between monitors that scale
                                    // differently.
                                    let scale = monitors
                                        .first()
                                        .map(|monitor| monitor.scale_factor());
                                    if platform_specific::is_x11()
                                        && monitors.iter().any(|monitor| {
                                            Some(monitor.scale_factor())
                                                != scale
                                        })
                                    {
                                        settings.position =
                                            core::window::Position::Default;
                                    }
                                    let monitors: Vec<_> = monitors
                                        .iter()
                                        .filter_map(conversion::monitor_bounds)
                                        .collect();
                                    settings =
                                        conversion::within(&monitors, settings);
                                }

                                let exit_on_close_request =
                                    settings.exit_on_close_request;

                                let visible = settings.visible;
                                let maximized = settings.maximized;
                                let restored_fullscreen =
                                    if platform_specific::is_x11() {
                                        visibility::X11RestoredFullscreen::new(
                                            settings.fullscreen,
                                            settings.position,
                                        )
                                    } else {
                                        visibility::X11RestoredFullscreen::None
                                    };

                                #[cfg(target_arch = "wasm32")]
                                let target =
                                    settings.platform_specific.target.clone();
                                let resize_border = settings.resize_border;
                                let window_attributes =
                                    conversion::window_attributes(
                                        settings,
                                        &title,
                                        scale_factor,
                                        monitor
                                            .or(event_loop.primary_monitor()),
                                        self.id.clone(),
                                        #[cfg(target_os = "linux")]
                                        winit::platform::wayland::ActiveEventLoopExtWayland::is_wayland(event_loop),
                                    )
                                    .with_visible(false);

                                #[cfg(target_arch = "wasm32")]
                                let window_attributes = {
                                    use winit::platform::web::WindowAttributesExtWebSys;
                                    window_attributes
                                        .with_canvas(self.canvas.take())
                                };

                                log::info!("Creating window {id:?}");

                                // On macOS, the `position` in `WindowAttributes` represents the "inner"
                                // position of the window; while on other platforms it's the "outer" position.
                                // We fix the inconsistency on macOS by positioning the window after creation.
                                #[cfg(target_os = "macos")]
                                let mut window_attributes = window_attributes;

                                #[cfg(target_os = "macos")]
                                let position =
                                    window_attributes.position.take();

                                let window = event_loop
                                    .create_window(window_attributes)
                                    .expect("Create window");

                                #[cfg(target_os = "macos")]
                                if let Some(position) = position {
                                    window.set_outer_position(position);
                                }

                                #[cfg(target_arch = "wasm32")]
                                {
                                    use winit::platform::web::WindowExtWebSys;

                                    let canvas = window
                                        .canvas()
                                        .expect("Get window canvas");

                                    let _ = canvas.set_attribute(
                                        "style",
                                        "display: block; width: 100%; height: 100%",
                                    );

                                    let window = web_sys::window().unwrap();
                                    let document = window.document().unwrap();
                                    let body = document.body().unwrap();

                                    let target = target.and_then(|target| {
                                        body.query_selector(&format!(
                                            "#{target}"
                                        ))
                                        .ok()
                                        .unwrap_or(None)
                                    });

                                    match target {
                                        Some(node) => {
                                            let _ = node
                                                .replace_with_with_node_1(
                                                    &canvas,
                                                )
                                                .expect(&format!(
                                                    "Could not replace #{}",
                                                    node.id()
                                                ));
                                        }
                                        None => {
                                            let _ = body
                                                .append_child(&canvas)
                                                .expect("Append canvas to HTML body");
                                        }
                                    };
                                }
                                let window: Arc<
                                    dyn winit::window::Window + 'static,
                                > = Arc::from(window);
                                #[cfg(feature = "a11y")]
                                self.init_adapter(
                                    event_loop,
                                    id,
                                    window.clone(),
                                    None,
                                );

                                self.process_event(
                                    event_loop,
                                    Some(Event::WindowCreated {
                                        id,
                                        window,
                                        exit_on_close_request,
                                        make_visible: visible,
                                        maximized,
                                        restored_fullscreen,
                                        on_open,
                                        resize_border,
                                    }),
                                );
                                #[cfg(feature = "a11y")]
                                self.process_event(
                                    event_loop,
                                    Some(Event::A11yAdapter(
                                        id,
                                        self.adapters[&id].0,
                                    )),
                                );
                            }
                            Control::Exit => {
                                self.process_event(
                                    event_loop,
                                    Some(Event::Exit),
                                );
                                event_loop.exit();
                                break;
                            }
                            Control::Crash(error) => {
                                self.error = Some(error);
                                event_loop.exit();
                            }
                            Control::SetAutomaticWindowTabbing(_enabled) => {
                                #[cfg(target_os = "macos")]
                                {
                                    use winit::platform::macos::ActiveEventLoopExtMacOS;
                                    event_loop
                                        .set_allows_automatic_window_tabbing(
                                            _enabled,
                                        );
                                }
                            }
                            Control::Dnd(e) => {
                                self.sender.start_send(Event::Dnd(e)).unwrap();
                            }
                            Control::ClipboardReadCompleted { window, failed } => {
                                self.sender
                                    .start_send(Event::ClipboardReadCompleted { window, failed })
                                    .unwrap();
                            }
                            Control::WindowHidden { id, hidden } => {
                                self.sender
                                    .start_send(Event::WindowHidden { id, hidden })
                                    .unwrap();
                            }
                            Control::WindowWmState { id, fill } => {
                                self.sender
                                    .start_send(Event::WindowWmState { id, fill })
                                    .unwrap();
                            }
                            #[cfg(feature = "a11y")]
                            Control::Accessibility(id, event) => {
                                self.process_event(
                                    event_loop,
                                    Some(Event::Accessibility(id, event)),
                                );
                            }
                            #[cfg(feature = "a11y")]
                            Control::AccessibilityEnabled(id, event) => {
                                self.process_event(
                                    event_loop,
                                    Some(Event::AccessibilityEnabled(
                                        id, event,
                                    )),
                                );
                            }
                            Control::PlatformSpecific(e) => {
                                self.sender
                                    .start_send(Event::PlatformSpecific(e))
                                    .unwrap();
                            }
                            Control::Winit(id, e) => {
                                #[cfg(wayland_platform)]
                                {
                                    if matches!(e, WindowEvent::RedrawRequested)
                                    {
                                        for id in crate::subsurface_widget::subsurface_ids(id) {
                                            _ = self.sender.unbounded_send(Event::Winit(
                                                id,
                                                WindowEvent::RedrawRequested,
                                                None,
                                            ));
                                        }
                                    } else if matches!(
                                        e,
                                        WindowEvent::CloseRequested
                                    ) {
                                        for id in crate::subsurface_widget::subsurface_ids(id) {
                                            _ = self.sender.start_send(Event::Winit(
                                                id,
                                                WindowEvent::CloseRequested,
                                                None,
                                            ));
                                        }
                                    }
                                }

                                self.sender
                                    .start_send(Event::Winit(id, e, None))
                                    .expect("Send event");
                            }
                            Control::StartDnd => {
                                self.sender
                                    .start_send(Event::StartDnd)
                                    .expect("Send event");
                            }
                            #[cfg(feature = "a11y")]
                            Control::InitAdapter(id, window, owner) => {
                                self.init_adapter(event_loop, id, window, owner);

                                self.process_event(
                                    event_loop,
                                    Some(Event::A11yAdapter(
                                        id,
                                        self.adapters[&id].0,
                                    )),
                                );
                            }
                            #[cfg(feature = "a11y")]
                            Control::UpdateAccessibility(id, update) => {
                                if let Some((_, _, adapter)) =
                                    self.adapters.get_mut(&id)
                                {
                                    let claims =
                                        crate::a11y::shows_modal(&update);
                                    adapter.update_if_active(|| update);
                                    self.host_focus.claims(id, claims);
                                    self.tell_host_focus();
                                }
                            }
                            #[cfg(feature = "a11y")]
                            Control::RoutesKeyboard(id) => {
                                self.host_focus.routes(id);
                                self.tell_host_focus();
                            }
                            #[cfg(all(feature = "a11y", wayland_platform))]
                            Control::KeyboardFocus(id, focused) => {
                                self.host_focus.keyboard(id, focused);
                                self.tell_host_focus();
                            }
                            #[cfg(feature = "a11y")]
                            Control::Cleanup(id) => {
                                // A popup that held the reader's focus gives
                                // it back to its window before it goes.
                                self.host_focus.release(id);
                                self.tell_host_focus();
                                self.host_focus.remove(id);
                                _ = self.adapters.remove(&id);
                                let _ = self
                                    .sender
                                    .unbounded_send(Event::A11yClosed(id));
                            }
                        },
                        _ => {
                            break;
                        }
                    },
                    task::Poll::Ready(_) => {
                        self.instance = None;
                        event_loop.exit();
                        break;
                    }
                };
            }
        }

        /// Tells each surface whose reader focus changed: see
        /// [`crate::a11y::HostFocus`].
        #[cfg(feature = "a11y")]
        fn tell_host_focus(&mut self) {
            let changes = self.host_focus.changes(self.adapters.keys().copied());
            for (id, focused) in changes {
                if let Some((_, window, adapter)) = self.adapters.get_mut(&id) {
                    adapter.process_event(
                        window.as_ref(),
                        &WindowEvent::Focused(focused),
                    );
                }
            }
        }

        #[cfg(feature = "a11y")]
        fn init_adapter(
            &mut self,
            event_loop: &(dyn winit::event_loop::ActiveEventLoop + 'static),
            id: core::window::Id,
            window: Arc<dyn winit::window::Window + 'static>,
            owner: Option<core::window::Id>,
        ) {
            self.host_focus.add(id, owner);
            use crate::a11y::*;
            use iced_accessibility::accesskit::{
                ActivationHandler, Node, NodeId, Role, Tree, TreeUpdate,
            };
            use iced_accessibility::accesskit_winit::Adapter;

            let node_id = iced_runtime::core::id::window_node_id();

            let activation_handler = WinitActivationHandler {
                event_loop: self.accessibility_proxy.clone(),
                proxy: self.control_sender.clone(),
                id,
                node_id,
                title: String::new(),
            };

            let action_handler = WinitActionHandler {
                event_loop: self.accessibility_proxy.clone(),
                id,
                proxy: self.control_sender.clone(),
            };

            let deactivation_handler = WinitDeactivationHandler {
                event_loop: self.accessibility_proxy.clone(),
                id,
                proxy: self.control_sender.clone(),
            };

            _ = self.adapters.insert(
                id,
                (
                    node_id,
                    window.clone(),
                    Adapter::with_direct_handlers(
                        event_loop,
                        window.as_ref(),
                        activation_handler,
                        action_handler,
                        deactivation_handler,
                    ),
                ),
            );
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        event_loop.run_app(runner).map_err(error::Error::EventLoop)
    }

    #[cfg(target_arch = "wasm32")]
    {
        use winit::platform::web::EventLoopExtWebSys;
        let _ = event_loop.spawn_app(runner);

        Ok(())
    }
}

// An accessibility tree can retain structurally necessary nodes that are
// explicitly hidden after clipping. Such nodes must not regain focus through
// a stale native action before the widget's ordinary event guard runs.
#[cfg(feature = "a11y")]
fn visible_accessibility_target(
    tree: &iced_accessibility::A11yTree,
    target: &core::widget::Id,
) -> bool {
    let target = iced_accessibility::A11yId::from(target.clone());
    tree.root().iter().chain(tree.children()).any(|node| {
        iced_accessibility::IdEq::eq(node.id(), &target)
            && !node.node().is_hidden()
    })
}

#[cfg(all(test, feature = "a11y"))]
mod accessibility_focus_tests {
    use super::visible_accessibility_target;
    use crate::core::widget::Id;
    use iced_accessibility::{
        A11yNode, A11yTree,
        accesskit::{Node, Role},
    };

    #[test]
    fn native_focus_requires_a_visible_existing_target() {
        let root = Id::unique();
        let child = Id::unique();
        let missing = Id::unique();
        let tree = A11yTree::node_with_child_tree(
            A11yNode::new(Node::new(Role::Window), root.clone()),
            A11yTree::leaf(Node::new(Role::Button), child.clone()),
        );
        assert!(visible_accessibility_target(&tree, &root));
        assert!(visible_accessibility_target(&tree, &child));
        assert!(!visible_accessibility_target(&tree, &missing));
    }

    #[test]
    fn native_focus_rejects_explicitly_hidden_root_and_child_nodes() {
        let root = Id::unique();
        let child = Id::unique();
        let mut parent = Node::new(Role::Window);
        parent.set_hidden();
        let mut button = Node::new(Role::Button);
        button.set_hidden();
        let tree = A11yTree::node_with_child_tree(
            A11yNode::new(parent, root.clone()),
            A11yTree::leaf(button, child.clone()),
        );
        // Structural membership remains available to other tree consumers.
        assert!(tree.contains(&root.clone().into()));
        assert!(tree.contains(&child.clone().into()));
        assert!(!visible_accessibility_target(&tree, &root));
        assert!(!visible_accessibility_target(&tree, &child));
    }

    #[test]
    fn native_focus_keeps_stable_named_identity_when_target_returns() {
        let original = Id::new("workspace-editor");
        // Native action IDs carry the numeric identity, while a rebuilt
        // widget can also retain the same stable name.
        let numeric = Id::from(u64::from(original.clone()));
        let rebuilt = Id::new("workspace-editor");
        let mut hidden = Node::new(Role::TextInput);
        hidden.set_hidden();
        let hidden = A11yTree::leaf(hidden, original.clone());
        assert!(!visible_accessibility_target(&hidden, &numeric));
        let returned = A11yTree::leaf(Node::new(Role::TextInput), original);
        assert!(visible_accessibility_target(&returned, &numeric));
        assert!(visible_accessibility_target(&returned, &rebuilt));
    }
}

enum Event<Message: 'static> {
    WindowCreated {
        id: window::Id,
        window: Arc<dyn winit::window::Window>,
        exit_on_close_request: bool,
        make_visible: bool,
        maximized: bool,
        restored_fullscreen: visibility::X11RestoredFullscreen,
        on_open: oneshot::Sender<window::Id>,
        resize_border: u32,
    },
    Exit,
    Dnd(dnd::DndEvent<dnd::DndSurface>),
    ClipboardReadCompleted {
        window: Option<window::Id>,
        failed: bool,
    },
    WindowHidden {
        id: window::Id,
        hidden: bool,
    },
    WindowWmState {
        id: window::Id,
        fill: visibility::X11FillState,
    },
    #[cfg(feature = "a11y")]
    Accessibility(window::Id, iced_accessibility::accesskit::ActionRequest),
    #[cfg(feature = "a11y")]
    AccessibilityEnabled(window::Id, bool),
    #[cfg(feature = "a11y")]
    A11yAdapter(window::Id, u64),
    #[cfg(feature = "a11y")]
    A11yClosed(window::Id),
    Winit(
        winit::window::WindowId,
        winit::event::WindowEvent,
        Option<std::time::Instant>,
    ),
    AboutToWait,
    UserEvent(Action<Message>),
    NewEvents(winit::event::StartCause),
    PlatformSpecific(crate::platform_specific::Event),
    StartDnd,
}

enum Control {
    ChangeFlow(winit::event_loop::ControlFlow),
    Exit,
    Crash(Error),
    #[cfg(feature = "a11y")]
    Cleanup(window::Id),
    CreateWindow {
        id: window::Id,
        settings: window::Settings,
        title: String,
        monitor: Option<winit::monitor::MonitorHandle>,
        on_open: oneshot::Sender<window::Id>,
        scale_factor: f64,
    },
    SetAutomaticWindowTabbing(bool),
    Dnd(dnd::DndEvent<dnd::DndSurface>),
    ClipboardReadCompleted {
        window: Option<window::Id>,
        failed: bool,
    },
    WindowHidden {
        id: window::Id,
        hidden: bool,
    },
    #[allow(dead_code)]
    WindowWmState {
        id: window::Id,
        fill: visibility::X11FillState,
    },
    #[cfg(feature = "a11y")]
    Accessibility(window::Id, iced_accessibility::accesskit::ActionRequest),
    #[cfg(feature = "a11y")]
    AccessibilityEnabled(window::Id, bool),
    #[cfg(feature = "a11y")]
    /// A surface's adapter, with the window it is a popup of, if it is one.
    InitAdapter(window::Id, Arc<dyn winit::window::Window>, Option<window::Id>),
    #[cfg(feature = "a11y")]
    /// A popup gets its window's keys from now on: see
    /// [`crate::a11y::HostFocus`].
    RoutesKeyboard(window::Id),
    #[cfg(all(feature = "a11y", wayland_platform))]
    /// The platform gave an SCTK surface the keyboard or took it: see
    /// [`crate::a11y::HostFocus`].
    KeyboardFocus(window::Id, bool),
    #[cfg(feature = "a11y")]
    UpdateAccessibility(window::Id, iced_accessibility::accesskit::TreeUpdate),
    PlatformSpecific(crate::platform_specific::Event),
    Winit(winit::window::WindowId, winit::event::WindowEvent),
    StartDnd,
}

// Parameters drop in reverse order. Drop the program and its cancellation
// guards before the runtime waits for their blocking tasks.
async fn run_instance<P>(
    mut runtime: Runtime<P::Executor, Proxy<P::Message>, Action<P::Message>>,
    mut program: program::Instance<P>,
    mut proxy: Proxy<P::Message>,
    boot: oneshot::Receiver<()>,
    mut event_receiver: mpsc::UnboundedReceiver<Event<P::Message>>,
    mut control_sender: mpsc::UnboundedSender<Control>,
    display_handle: winit::event_loop::OwnedDisplayHandle,
    is_daemon: bool,
    is_wayland: bool,
    _request_resize_events: bool,
    graphics_settings: graphics::Settings,
    default_fonts: Vec<Cow<'static, [u8]>>,
    mut _system_theme: oneshot::Receiver<theme::Mode>,
) where
    P: Program + 'static,
    P::Theme: theme::Base,
{
    use winit::event;
    use winit::event_loop::ControlFlow;

    _ = boot.await.expect("Receive boot");

    let mut platform_specific_handler =
        crate::platform_specific::PlatformSpecific::default();
    #[cfg(wayland_platform)]
    if is_wayland {
        platform_specific_handler = platform_specific_handler.with_wayland(
            control_sender.clone(),
            proxy.raw.clone(),
            display_handle.clone(),
        );
    }

    let mut window_manager: WindowManager<
        P,
        <<P as Program>::Renderer as compositor::Default>::Compositor,
    > = WindowManager::new();
    let mut is_window_opening = !is_daemon;

    let mut compositor = None;
    let mut recovery = recovery::Recovery::default();
    let mut input_hold = input_hold::InputHoldQueue::default();
    let mut events = Vec::new();
    let mut messages = Vec::new();
    let mut actions = 0;

    let mut ui_caches = FxHashMap::default();
    let mut user_interfaces = ManuallyDrop::new(FxHashMap::default());
    let mut clipboard = Clipboard::unconnected();
    let mut x11_visibility =
        x11_visibility::Watcher::new(control_sender.clone(), proxy.raw.clone());
    let mut cur_dnd_surface: Option<window::Id> = None;

    let mut dnd_surface: Option<
        Arc<Box<dyn HasWindowHandle + Send + Sync + 'static>>,
    > = None;
    let mut dnd_surface_id: Option<window::Id> = None;

    #[cfg(feature = "a11y")]
    let mut a11y_enabled = std::collections::HashSet::new();
    #[cfg(feature = "a11y")]
    let mut a11y_roots = std::collections::HashMap::new();

    #[cfg(all(feature = "linux-theme-detection", target_os = "linux"))]
    let mut system_theme = {
        let to_mode = |color_scheme| match color_scheme {
            mundy::ColorScheme::NoPreference => theme::Mode::None,
            mundy::ColorScheme::Light => theme::Mode::Light,
            mundy::ColorScheme::Dark => theme::Mode::Dark,
        };

        runtime.run(
            mundy::Preferences::stream(mundy::Interest::ColorScheme)
                .map(move |preferences| {
                    Action::System(system::Action::NotifyTheme(to_mode(
                        preferences.color_scheme,
                    )))
                })
                .boxed(),
        );

        runtime
            .enter(|| {
                mundy::Preferences::once_blocking(
                    mundy::Interest::ColorScheme,
                    core::time::Duration::from_millis(200),
                )
            })
            .map(|preferences| to_mode(preferences.color_scheme))
            .unwrap_or_default()
    };

    #[cfg(not(all(feature = "linux-theme-detection", target_os = "linux")))]
    let mut system_theme =
        _system_theme.try_recv().ok().flatten().unwrap_or_default();

    log::info!("System theme: {system_theme:?}");

    macro_rules! run_action {
        ($action:expr) => {
            run_action(
                $action,
                &program,
                &mut runtime,
                &mut compositor,
                &mut events,
                &mut messages,
                &mut clipboard,
                &mut control_sender,
                &mut user_interfaces,
                &mut window_manager,
                &mut ui_caches,
                &mut is_window_opening,
                &mut system_theme,
                &mut platform_specific_handler,
                &mut dnd_surface,
                &mut dnd_surface_id,
                &mut x11_visibility,
                is_daemon,
            )
        };
    }

    let frame_clock = crate::runtime::frame::Clock::new();
    if frame_clock.is_some() {
        // The frame observer reads how presenting each frame went.
        graphics::present::enable();
    }

    'next_event: loop {
        // Empty the queue if possible
        let event = if let Ok(event) = event_receiver.try_recv() {
            Some(event)
        } else {
            event_receiver.next().await
        };

        let Some(event) = event else {
            break;
        };
        let _handling = frame_clock.as_ref().map(crate::runtime::frame::Clock::handling);

        match event {
            Event::WindowCreated {
                id,
                window,
                exit_on_close_request,
                make_visible,
                maximized,
                restored_fullscreen,
                on_open,
                resize_border,
            } => {
                #[cfg(wayland_platform)]
                platform_specific_handler.send_wayland(
                    platform_specific::Action::TrackWindow(window.clone(), id),
                );
                if compositor.is_none() {
                    match create_compositor::<P>(
                        window.clone(),
                        CreateCompositor {
                            proxy: &proxy,
                            runtime: &mut runtime,
                            display_handle: &display_handle,
                            graphics_settings: &graphics_settings,
                            default_fonts: &default_fonts,
                            backend: None,
                        },
                    )
                    .await
                    {
                        Ok(comp) => {
                            compositor = Some(comp);
                        }
                        Err(error) => {
                            control_sender
                                .start_send(Control::Crash(
                                    Error::GraphicsCreationFailed(error),
                                ))
                                .expect("Send control message");
                            continue;
                        }
                    }
                }

                let window_theme = window
                    .theme()
                    .map(conversion::theme_mode)
                    .unwrap_or_default();

                if system_theme != window_theme {
                    system_theme = window_theme;

                    runtime.broadcast(subscription::Event::SystemThemeChanged(
                        window_theme,
                    ));
                }

                let is_first = window_manager.is_empty();
                let compositor: &mut <<P as Program>::Renderer as compositor::Default>::Compositor =
                    compositor.as_mut().expect("Compositor must be initialized");
                let window = window_manager.insert(
                    id,
                    window,
                    &program,
                    compositor,
                    exit_on_close_request,
                    system_theme,
                    resize_border,
                );
                window.restored_fullscreen = restored_fullscreen;

                window.raw.set_theme(conversion::window_theme(
                    window.state.theme_mode(),
                ));

                debug::theme_changed(|| {
                    if is_first {
                        theme::Base::palette(window.state.theme())
                    } else {
                        None
                    }
                });

                let logical_size = window.state.logical_size();

                let _ = user_interfaces.insert(
                    id,
                    build_user_interface(
                        &program,
                        user_interface::Cache::default(),
                        &mut window.renderer,
                        logical_size,
                        id,
                        window.raw.clone(),
                        &mut window.dnd_rectangles_cache,
                        &mut clipboard,
                    ),
                );
                let _ = ui_caches.remove(&id);

                x11_visibility.watch(id, window.raw.as_ref());

                // X11 window managers disregard what a window asked for before
                // it was shown.
                let maximize_when_shown =
                    maximized && platform_specific::is_x11();
                if make_visible {
                    window.raw.set_visible(true);
                    if maximize_when_shown {
                        window.raw.set_maximized(true);
                    }
                } else {
                    window.visibility.withhold();
                    window.maximize_when_shown = maximize_when_shown;
                }

                events.push((
                    Some(id),
                    core::Event::Window(window::Event::Opened {
                        position: window.position(),
                        size: window.logical_size(),
                    }),
                ));

                if clipboard.window_id().is_none() {
                    clipboard = Clipboard::connect(
                        window.raw.clone(),
                        crate::clipboard::ControlSender {
                            sender: control_sender.clone(),
                            proxy: proxy.raw.clone(),
                        },
                    );
                }

                let _ = on_open.send(id);
                is_window_opening = false;
            }
            Event::NewEvents(event::StartCause::Init) => {
                for (_id, window) in window_manager.iter_mut() {
                    window.request_frame();
                }
            }
            Event::NewEvents(event::StartCause::ResumeTimeReached {
                ..
            }) => {
                if recovery.is_due(Instant::now()) {
                    // The graphics device was lost. Another takes its place,
                    // and every window draws again. Until then each shows
                    // its last frame and works on.
                    match window_manager.first().map(|window| window.raw.clone())
                    {
                        None => {
                            // The next window makes its own.
                            recovery::discard(compositor.take());
                            recovery.restored(Instant::now());
                        }
                        Some(raw) => {
                            // A window can belong to one swapchain at a time.
                            for (_id, window) in window_manager.iter_mut() {
                                recovery::discard(window.surface.take());
                            }

                            match create_compositor::<P>(
                                raw,
                                CreateCompositor {
                                    proxy: &proxy,
                                    runtime: &mut runtime,
                                    display_handle: &display_handle,
                                    graphics_settings: &graphics_settings,
                                    default_fonts: &default_fonts,
                                    // The only one that loses a device.
                                    // Falling back to drawing in software
                                    // would last until the application is
                                    // restarted, and what widgets cached for
                                    // the GPU can't be drawn that way.
                                    backend: Some("wgpu"),
                                },
                            )
                            .await
                            {
                                Ok(mut replacement) => {
                                    for (_id, window) in
                                        window_manager.iter_mut()
                                    {
                                        window.replace_graphics(
                                            &mut replacement,
                                        );
                                        // Not asked of the window system: it
                                        // may hold a redraw until it has shown
                                        // the frame that was never presented.
                                        control_sender
                                            .start_send(Control::Winit(
                                                window.raw.id(),
                                                WindowEvent::RedrawRequested,
                                            ))
                                            .expect("Send redraw event");
                                    }
                                    recovery::discard(
                                        compositor.replace(replacement),
                                    );
                                    recovery.restored(Instant::now());
                                    log::warn!("Graphics restored");
                                }
                                Err(error) => {
                                    log::error!(
                                        "Could not restore graphics: {error}"
                                    );
                                    recovery.failed(Instant::now());
                                }
                            }
                        }
                    }
                }

                window_manager.request_due_redraws(Instant::now());
                if let Some(redraw_at) =
                    recovery.sooner(window_manager.redraw_at())
                {
                    let _ = control_sender.start_send(Control::ChangeFlow(
                        ControlFlow::WaitUntil(redraw_at),
                    ));
                } else {
                    let _ = control_sender
                        .start_send(Control::ChangeFlow(ControlFlow::Wait));
                }
            }
            Event::UserEvent(action) => {
                let exited = run_action!(action);
                if exited {
                    runtime.track(None.into_iter());
                }
                actions += 1;
            }
            Event::Winit(window_id, event::WindowEvent::RedrawRequested, _) => {
                let Some(mut current_compositor) = compositor.as_mut() else {
                    continue;
                };

                let Some((id, mut window)) =
                    window_manager.get_mut_alias(window_id)
                else {
                    continue;
                };
                window.redraw_requested = false;
                // This frame is the one a paced animation was waiting for.
                window.frame_started();

                if recovery.is_waiting() {
                    window.needs_draw = true;
                    continue;
                }

                if !window.state.is_ready() {
                    control_sender
                        .start_send(Control::Winit(
                            window.raw.id(),
                            WindowEvent::RedrawRequested,
                        ))
                        .expect("Send redraw event");
                    continue;
                }
                // An occluded window shows nothing, so once it has presented
                // it neither draws nor presents, and its animations and
                // timed redraws lapse rather than wake the loop for frames
                // no one sees. The window draws in full when it can be seen
                // again, and its widgets renew their requests. One that the
                // application hasn't shown yet doesn't draw at all. See
                // `visibility::Visibility`.
                if window.visibility.skips_frames() {
                    window.needs_draw = true;
                    continue;
                }
                // XX must force update to corner radius before the surface is committed.
                #[cfg(wayland_platform)]
                if (window.surface_version != window.state.surface_version()
                    || window.logical_size() != window.state.logical_size())
                    && !crate::subsurface_widget::is_subsurface(window_id)
                {
                    platform_specific_handler.send_wayland(
                        platform_specific::Action::ResizeWindow(id),
                    );
                    window.redraw_requested = true;
                    control_sender
                        .start_send(Control::Winit(
                            window.raw.id(),
                            WindowEvent::RedrawRequested,
                        ))
                        .expect("Send redraw event");
                }
                window.redraw_requested = false;

                let mut physical_size = window.state.physical_size();
                let mut logical_size = window.state.logical_size();

                if physical_size.width == 0 || physical_size.height == 0 {
                    continue;
                }

                let freshly_built = match ensure_window_interface(
                    id,
                    window,
                    &program,
                    &mut user_interfaces,
                    &mut ui_caches,
                    &mut clipboard,
                ) {
                    Some(fresh) => fresh,
                    None => continue,
                };
                if freshly_built {
                    physical_size = window.state.physical_size();
                    logical_size = window.state.logical_size();
                    if physical_size.width == 0 || physical_size.height == 0 {
                        continue;
                    }
                }

                // Window was resized between redraws
                if window.surface_version != window.state.surface_version() {
                    if !freshly_built {
                        let ui = user_interfaces
                            .remove(&id)
                            .expect("Remove user interface");

                        let layout_span = debug::layout(id);
                        let _ = user_interfaces.insert(
                            id,
                            ui.relayout(logical_size, &mut window.renderer),
                        );
                        layout_span.finish();
                    }

                    if let Some(surface) = &mut window.surface {
                        current_compositor.configure_surface(
                            surface,
                            physical_size.width,
                            physical_size.height,
                        );
                    }

                    window.surface_version = window.state.surface_version();
                }

                let redraw_event = core::Event::Window(
                    window::Event::RedrawRequested(Instant::now()),
                );

                let cursor = window.state.cursor();

                let mut interface =
                    user_interfaces.get_mut(&id).expect("Get user interface");

                // A frame that only an animation asked for, while the
                // interface is exactly as it was last drawn, presents the
                // renderer's retained drawing again, which the renderer
                // animates from its clock. Any other reason for this frame
                // draws the window, and the widgets renew their animation
                // requests on its redraw event.
                let retained = !window.needs_draw
                    && window.animation.is_animating()
                    && interface.is_drawn();

                if !retained {
                    window.needs_draw = false;
                    clipboard.set_read_window(id);

                    let interact_span = debug::interact(id);
                    let mut redraw_count = 0;

                    let state = loop {
                        let message_count = messages.len();
                        let (state, _) = interface.update(
                            slice::from_ref(&redraw_event),
                            cursor,
                            &mut window.renderer,
                            &mut clipboard,
                            &mut messages,
                        );

                        if message_count == messages.len()
                            && !state.has_layout_changed()
                        {
                            break state;
                        }

                        if redraw_count >= 2 {
                            let cause = state
                                .layout_invalidation()
                                .map_or_else(
                                    || "a message".to_owned(),
                                    ToString::to_string,
                                );
                            log::warn!(
                                "More than 3 consecutive RedrawRequested events \
                                        produced layout invalidation, last by {cause}"
                            );

                            break state;
                        }

                        redraw_count += 1;

                        if !messages.is_empty() {
                            let caches: FxHashMap<_, _> =
                                ManuallyDrop::into_inner(user_interfaces)
                                    .into_iter()
                                    .map(|(id, interface)| {
                                        (id, interface.into_cache())
                                    })
                                    .collect();

                            let actions =
                                update(&mut program, &mut runtime, &mut messages);

                            user_interfaces =
                                ManuallyDrop::new(build_user_interfaces_with_deferral(
                                    &program,
                                    &mut window_manager,
                                    caches,
                                    &mut ui_caches,
                                    &mut clipboard,
                                ));

                            for action in actions {
                                // Defer all window actions to avoid compositor
                                // race conditions while redrawing
                                if let Action::Window(_) = action {
                                    proxy.send_action(action);
                                    continue;
                                }

                                _ = run_action!(action);
                            }

                            for (window_id, window) in window_manager.iter_mut() {
                                // We are already redrawing this window
                                if window_id == id {
                                    continue;
                                }

                                window.request_frame();
                            }

                            let Some(next_compositor) = compositor.as_mut() else {
                                continue 'next_event;
                            };

                            current_compositor = next_compositor;
                            window = window_manager.get_mut(id).unwrap();

                            let Some(freshly_built) = ensure_window_interface(
                                id,
                                window,
                                &program,
                                &mut user_interfaces,
                                &mut ui_caches,
                                &mut clipboard,
                            ) else {
                                continue 'next_event;
                            };

                            // Window scale factor changed during a redraw request
                            if logical_size != window.state.logical_size() {
                                logical_size = window.state.logical_size();

                                if !freshly_built {
                                    log::debug!(
                                        "Window scale factor changed during a redraw request"
                                    );

                                    let ui = user_interfaces
                                        .remove(&id)
                                        .expect("Remove user interface");

                                    let layout_span = debug::layout(id);
                                    let _ = user_interfaces.insert(
                                        id,
                                        ui.relayout(logical_size, &mut window.renderer),
                                    );
                                    layout_span.finish();
                                }
                            }

                            interface = user_interfaces.get_mut(&id).unwrap();
                        }
                    };
                    interact_span.finish();

                    let draw_span = debug::draw(id);
                    // Finding the focused widget for the accessibility tree
                    // is an operation, which leaves the interface undrawn,
                    // so it runs before the draw: otherwise no frame of an
                    // accessible window could only present.
                    #[cfg(feature = "a11y")]
                    let focused = a11y_enabled
                        .contains(&id)
                        .then(|| {
                            let mut focused = crate::a11y::Focused::default();
                            interface.operate(&window.renderer, &mut focused);
                            focused
                        });
                    interface.draw(
                        &mut window.renderer,
                        window.state.theme(),
                        &renderer::Style {
                            icon_color: window.state.icon_color(),
                            text_color: window.state.text_color(),
                            scale_factor: window.state.scale_factor(),
                        },
                        cursor,
                    );
                    #[cfg(feature = "a11y")]
                    if let Some(focused) = focused {
                        if let Some(root) = a11y_roots.get(&id) {
                            let update = crate::a11y::tree_update(
                                *root,
                                program.title(id),
                                interface.a11y_nodes(cursor),
                                focused.id,
                                window.state.scale_factor(),
                            );
                            let _ = control_sender.unbounded_send(
                                Control::UpdateAccessibility(id, update),
                            );
                        }
                    }
                    platform_specific_handler
                        .update_subsurfaces(id, window.raw.rwh_06_window_handle());
                    draw_span.finish();

                    if let user_interface::State::Updated {
                        redraw_request,
                        animation_request,
                        input_method,
                        mouse_interaction,
                        ..
                    } = state
                    {
                        window.request_redraw(redraw_request);
                        window.animation = animation_request;
                        window.request_input_method(input_method);
                        window.update_mouse(mouse_interaction);
                    } else {
                        window.animation = window::AnimationRequest::None;
                    }

                }

                runtime.broadcast(subscription::Event::Interaction {
                    window: id,
                    event: redraw_event,
                    status: core::event::Status::Ignored,
                });

                if !retained {
                    window.draw_preedit();
                }

                let present_span = debug::present(id);
                graphics::present::begin();
                let presented = match &mut window.surface {
                    Some(surface) => current_compositor.present(
                        &mut window.renderer,
                        surface,
                        window.state.viewport(),
                        window.state.background_color(),
                        || window.raw.pre_present_notify(),
                    ),
                    None => Err(compositor::SurfaceError::Lost),
                };
                graphics::present::end();
                match presented {
                    Ok(()) => {
                        present_span.finish();
                        let appears = window.visibility.presented();
                        if appears {
                            window.raw.set_visible(true);
                            if window.maximize_when_shown {
                                window.raw.set_maximized(true);
                            }
                        }
                        // X11 drops what is drawn before a window is mapped,
                        // so its picture comes with the next frame unless the
                        // window is already obscured and skips further frames.
                        if window.visibility.notifies_presented(
                            appears,
                            platform_specific::is_x11(),
                        ) {
                            runtime::frame::presented(id);
                        }
                        if let Some(clock) = &frame_clock {
                            clock.presented();
                        }
                    }
                    Err(error) => match error {
                        compositor::SurfaceError::OutOfMemory
                        | compositor::SurfaceError::DeviceLost => {
                            present_span.finish();

                            log::error!("Graphics stopped: {error}");
                            window.needs_draw = true;
                            recovery.lost(Instant::now());
                            if let Some(retry_at) = recovery.sooner(None) {
                                let _ = control_sender.start_send(
                                    Control::ChangeFlow(
                                        ControlFlow::WaitUntil(retry_at),
                                    ),
                                );
                            }
                        }
                        compositor::SurfaceError::Outdated
                        | compositor::SurfaceError::Lost => {
                            present_span.finish();

                            // Reconfigure surface and try redrawing
                            let physical_size = window.state.physical_size();

                            if error == compositor::SurfaceError::Lost {
                                // The old one goes first: a window can
                                // belong to one swapchain at a time.
                                recovery::discard(window.surface.take());
                                window.surface =
                                    Some(current_compositor.create_surface(
                                        window.raw.clone(),
                                        physical_size.width,
                                        physical_size.height,
                                    ));
                            } else if let Some(surface) = &mut window.surface {
                                current_compositor.configure_surface(
                                    surface,
                                    physical_size.width,
                                    physical_size.height,
                                );
                            }

                            window.request_frame();
                        }
                        _ => {
                            present_span.finish();

                            log::error!(
                                "Error {error:?} when \
                                        presenting surface."
                            );

                            // Try rendering all windows again next frame.
                            for (_id, window) in window_manager.iter_mut() {
                                window.request_frame();
                            }
                        }
                    },
                }

                if let Some(window) = window_manager.get_mut(id) {
                    window.schedule_animation(Instant::now());
                }
            }
            Event::Winit(window_id, event, arrived_at) => {
                if !is_daemon
                    && matches!(event, winit::event::WindowEvent::Destroyed)
                    && !is_window_opening
                    && window_manager.is_empty()
                {
                    runtime.track(None.into_iter());
                    control_sender
                        .start_send(Control::Exit)
                        .expect("Send control action");

                    continue;
                }

                let Some((id, window)) =
                    window_manager.get_mut_alias(window_id)
                else {
                    continue;
                };
                // A frame requested until this input is handled shows it,
                // and presents at the display's next refresh.
                window.note_event(&event);
                // Initiates a drag resize window state when found.
                if let Some(func) = window.drag_resize_window_func.as_mut() {
                    // A scrollbar against the window's edge keeps its
                    // scroller from the border that lies over it.
                    let held =
                        window.mouse_interaction == mouse::Interaction::Scroller;
                    match func(window.raw.as_ref(), &event, held) {
                        drag_resize::Border::Consumed => continue,
                        drag_resize::Border::Crossed(on) => {
                            window.cross_resize_border(on);
                        }
                        drag_resize::Border::Pass => {}
                    }
                }
                match event {
                    winit::event::WindowEvent::SurfaceResized(_) => {
                        window.request_frame();
                    }
                    winit::event::WindowEvent::PointerButton {
                        state: winit::event::ElementState::Pressed,
                        ..
                    }
                    | winit::event::WindowEvent::KeyboardInput {
                        event:
                            winit::event::KeyEvent {
                                state: winit::event::ElementState::Pressed,
                                ..
                            },
                        is_synthetic: false,
                        ..
                    } => {
                        window.restored_fullscreen.cancel_pending();
                    }
                    winit::event::WindowEvent::Occluded(occluded) => {
                        log::debug!(
                            target: "iced::winit::visibility",
                            "window {id:?} occluded={occluded}"
                        );
                        if window.visibility.set_occluded(occluded) {
                            window.request_draw();
                        } else if window.visibility.skips_frames() {
                            window.pause_for_visibility();
                            // Such as one that X11 maps behind a screen locker.
                            if window.visibility.notifies_when_obscured() {
                                runtime::frame::presented(id);
                            }
                        }
                        if let Some(obscured) =
                            window.visibility.take_reported_obscured()
                        {
                            runtime.broadcast(
                                subscription::Event::Interaction {
                                    window: id,
                                    event: core::Event::Window(
                                        window::Event::Occluded(obscured),
                                    ),
                                    status: core::event::Status::Ignored,
                                },
                            );
                        }
                    }
                    winit::event::WindowEvent::ThemeChanged(theme) => {
                        let mode = conversion::theme_mode(theme);

                        if mode != system_theme {
                            system_theme = mode;

                            runtime.broadcast(
                                subscription::Event::SystemThemeChanged(mode),
                            );
                        }
                    }
                    _ => {}
                }

                if matches!(event, winit::event::WindowEvent::CloseRequested)
                    && window.exit_on_close_request
                {
                    _ = run_action!(Action::Window(
                        runtime::window::Action::Close(id)
                    ));
                } else {
                    if window.state.update(&program, window.raw.as_ref(), &event)
                    {
                        window.request_draw();
                    }

                    // A move or scale change can put the window on another
                    // display; a display reconfigured while the window was
                    // away refreshes at its new rate when it returns.
                    if matches!(
                        event,
                        winit::event::WindowEvent::Moved(_)
                            | winit::event::WindowEvent::ScaleFactorChanged {
                                ..
                            }
                            | winit::event::WindowEvent::Focused(true)
                            | winit::event::WindowEvent::Occluded(false)
                    ) {
                        window.display_may_have_changed();
                    }

                    #[cfg(target_os = "macos")]
                    if matches!(
                        event,
                        winit::event::WindowEvent::Focused(true)
                    ) || matches!(
                        &event,
                        winit::event::WindowEvent::ModifiersChanged(held)
                            if held.state().alt_key()
                    ) {
                        option_key::read_layout();
                        window.follow_option_key();
                    }

                    #[cfg(wayland_platform)]
                    if matches!(
                        event,
                        winit::event::WindowEvent::Focused(_)
                            | winit::event::WindowEvent::ModifiersChanged(_)
                    ) {
                        use winit_wayland::WindowExtWayland;

                        let layout = window.raw.keyboard_layout();
                        let changed = match (&window.keyboard_layout, &layout) {
                            (Some(old), Some(new)) => !std::sync::Arc::ptr_eq(old, new),
                            (None, None) => false,
                            _ => true,
                        };
                        if changed {
                            let mapped = layout.as_ref().map(|keys| {
                                keys.iter()
                                    .map(|&(physical, base, shifted)| core::keyboard::LayoutKey {
                                        physical: conversion::physical_key(physical),
                                        base,
                                        shifted,
                                    })
                                    .collect()
                            });
                            window.keyboard_layout = layout;
                            events.push((
                                Some(id),
                                core::Event::Window(core::window::Event::KeyboardLayoutChanged(
                                    mapped,
                                )),
                            ));
                        }
                    }

                    if let Some(event) = conversion::window_event(
                        event,
                        window.state.scale_factor(),
                        window.state.modifiers(),
                        window.raw.as_ref(),
                    ) {
                        events.push((Some(id), event));
                        if let (Some(clock), Some(arrived_at)) =
                            (&frame_clock, arrived_at)
                        {
                            clock.queue_key_press(arrived_at);
                        }
                    }
                }
            }
            Event::AboutToWait => {
                if actions > 0 {
                    proxy.free_slots(actions);
                    actions = 0;
                }
                let holding = runtime::window::is_holding_input();
                if !events.is_empty() && (holding || !input_hold.is_empty()) {
                    input_hold.hold_from(
                        &mut events,
                        |id| {
                            window_manager
                                .get(id)
                                .map_or(mouse::Cursor::Unavailable, |w| {
                                    w.state.cursor()
                                })
                        },
                        |event| {
                            if holding {
                                runtime::window::observe_held_input(event);
                            }
                        },
                    );
                }
                let has_replay = !holding && !input_hold.is_empty();
                let skip = events.is_empty() && messages.is_empty() && !has_replay;

                if skip && window_manager.is_idle() {
                    window_manager.input_handled();
                    continue;
                }

                platform_specific_handler.route_keyboard_grabs(
                    &mut events,
                    |id| window_manager.get(id).is_some(),
                );

                let mut uis_stale = false;
                let mut resized = false;
                for (id, window) in window_manager.iter_mut() {
                    if !holding && input_hold.is_empty() {
                        input_hold.track_cursor(id, window.state.cursor());
                    }
                    if skip && !window.resize_enabled {
                        continue;
                    }
                    let mut window_events = vec![];

                    events.retain(|(window_id, event)| {
                        if *window_id == Some(id) {
                            window_events.push(event.clone());
                            false
                        } else {
                            true
                        }
                    });
                    #[cfg(wayland_platform)]
                    let appended_resize = {
                        let requested = !window.visibility.skips_frames()
                            && ((is_wayland && _request_resize_events)
                                || window.resize_enabled);
                        if requested {
                            window_events.push(core::Event::PlatformSpecific(
                                core::event::PlatformSpecific::Wayland(
                                    core::event::wayland::Event::RequestResize,
                                ),
                            ));
                        }
                        requested
                    };
                    if window_events.is_empty() {
                        // Application messages are processed below. An empty
                        // window batch has no widget input to route and must
                        // not materialize an occluded/hidden window's UI.
                        continue;
                    }

                    let interact_span = debug::interact(id);
                    clipboard.set_read_window(id);
                    if ensure_window_interface(
                        id,
                        window,
                        &program,
                        &mut user_interfaces,
                        &mut ui_caches,
                        &mut clipboard,
                    )
                    .is_none()
                    {
                        interact_span.finish();
                        continue;
                    }
                    let (ui_state, statuses) = user_interfaces
                        .get_mut(&id)
                        .expect("Get user interface")
                        .update(
                            &window_events,
                            window.state.cursor(),
                            &mut window.renderer,
                            &mut clipboard,
                            &mut messages,
                        );
                    let mut needs_redraw = !messages.is_empty();
                    if let Some(requested_size) =
                        clipboard.requested_logical_size.lock().unwrap().take()
                    {
                        // As the Wayland surface paths do: rounded up from
                        // the widget's own size, and asked for in physical
                        // pixels, which the window's scale factor, the
                        // application's included, relates it to.
                        let requested_physical_size: PhysicalSize<u32> =
                            winit::dpi::PhysicalSize::new(
                                (requested_size.width as f64
                                    * window.state.scale_factor())
                                .ceil() as u32,
                                (requested_size.height as f64
                                    * window.state.scale_factor())
                                .ceil() as u32,
                            );

                        let physical_size = window.state.physical_size();
                        if requested_physical_size.width != physical_size.width
                            || requested_physical_size.height
                                != physical_size.height
                        {
                            // FIXME what to do when we are stuck in a configure event/resize request loop
                            // We don't have control over how winit handles this.
                            window.resize_enabled = true;
                            resized = true;
                            needs_redraw = true;
                            let s = winit::dpi::Size::Physical(
                                requested_physical_size,
                            );
                            _ = window.raw.request_surface_size(s);
                            window.raw.set_min_surface_size(Some(s));
                            window.raw.set_max_surface_size(Some(s));

                            let _ = window.state.update(
                                &program,
                                window.raw.as_ref(),
                                &WindowEvent::SurfaceResized(
                                    requested_physical_size,
                                ),
                            );
                            window.state.synchronize(
                                &program,
                                id,
                                window.raw.as_ref(),
                            );
                        }
                    }

                    #[cfg(feature = "unconditional-rendering")]
                    window.request_redraw(window::RedrawRequest::NextFrame);

                    if needs_redraw {
                        window.request_redraw(
                            core::window::RedrawRequest::NextFrame,
                        );
                    }
                    match ui_state {
                        user_interface::State::Updated {
                            redraw_request: _redraw_request,
                            mouse_interaction,
                            ..
                        } => {
                            let mouse_changed =
                                window.mouse_interaction != mouse_interaction;

                            window.update_mouse(mouse_interaction);

                            if mouse_changed {
                                window.request_redraw(
                                    core::window::RedrawRequest::NextFrame,
                                );
                            }

                            #[cfg(not(feature = "unconditional-rendering"))]
                            window.request_redraw(_redraw_request);
                        }
                        user_interface::State::Outdated => {
                            uis_stale = true;
                        }
                    }

                    // The resize request appended above only asks this
                    // window's widgets to report their size. No subscription
                    // reads it, and broadcasting it on every batch filled
                    // listeners' queues (#3644).
                    #[cfg(wayland_platform)]
                    if appended_resize {
                        let _ = window_events.pop();
                    }

                    for (event, status) in
                        window_events.into_iter().zip(statuses.into_iter())
                    {
                        runtime.broadcast(subscription::Event::Interaction {
                            window: id,
                            event,
                            status,
                        });
                    }

                    interact_span.finish();
                }

                for (id, event) in events.drain(..) {
                    if id.is_none()
                        && matches!(
                            event,
                            core::Event::Keyboard(_)
                                | core::Event::Touch(_)
                                | core::Event::Mouse(_)
                        )
                    {
                        _ = control_sender
                            .start_send(Control::ChangeFlow(ControlFlow::Wait));
                        continue;
                    }
                    runtime.broadcast(subscription::Event::Interaction {
                        window: id.unwrap_or(window::Id::NONE),
                        event,
                        status: core::event::Status::Ignored,
                    });
                }

                if let Some(clock) = &frame_clock {
                    clock.dispatch_key_presses();
                }

                let mut exited = false;
                if !messages.is_empty() || uis_stale {
                    uis_stale = false;
                    let cached_interfaces: FxHashMap<_, _> =
                        ManuallyDrop::into_inner(user_interfaces)
                            .into_iter()
                            .map(|(id, ui)| (id, ui.into_cache()))
                            .collect();

                    let actions =
                        update(&mut program, &mut runtime, &mut messages);

                    user_interfaces = ManuallyDrop::new(build_user_interfaces_with_deferral(
                        &program,
                        &mut window_manager,
                        cached_interfaces,
                        &mut ui_caches,
                        &mut clipboard,
                    ));

                    for action in actions {
                        if run_action!(action) {
                            runtime.track(None.into_iter());
                            exited = true;
                        }
                    }

                    platform_specific_handler.retain_subsurfaces(|id| {
                        window_manager.get(id).is_some()
                            || dnd_surface_id == Some(id)
                    });

                    for (_id, window) in window_manager.iter_mut() {
                        window.request_frame();
                    }
                }

                const MAX_SETTLE_TURNS: usize = 32;
                if !exited
                    && !runtime::window::is_holding_input()
                    && !input_hold.is_empty()
                {
                    let mut replayed_any = false;
                    let mut replay_exited = false;
                    loop {
                        let mut settle_turns = 0;
                        while (!messages.is_empty() || uis_stale)
                            && settle_turns < MAX_SETTLE_TURNS
                        {
                            settle_turns += 1;
                            uis_stale = false;
                            let cached_interfaces: FxHashMap<_, _> =
                                ManuallyDrop::into_inner(user_interfaces)
                                    .into_iter()
                                    .map(|(id, ui)| (id, ui.into_cache()))
                                    .collect();

                            let actions = update(
                                &mut program,
                                &mut runtime,
                                &mut messages,
                            );

                            user_interfaces = ManuallyDrop::new(
                                build_user_interfaces_with_deferral(
                                    &program,
                                    &mut window_manager,
                                    cached_interfaces,
                                    &mut ui_caches,
                                    &mut clipboard,
                                ),
                            );

                            for action in actions {
                                if run_action!(action) {
                                    runtime.track(None.into_iter());
                                    replay_exited = true;
                                }
                            }

                            platform_specific_handler.retain_subsurfaces(|id| {
                                window_manager.get(id).is_some()
                                    || dnd_surface_id == Some(id)
                            });

                            if replay_exited
                                || runtime::window::is_holding_input()
                            {
                                break;
                            }
                        }

                        if replay_exited
                            || runtime::window::is_holding_input()
                        {
                            break;
                        }
                        if !messages.is_empty() || uis_stale {
                            proxy.raw.wake_up();
                            break;
                        }

                        let Some(held) = input_hold.pop_next() else {
                            break;
                        };
                        replayed_any = true;

                        let mut single = vec![(held.window, held.event)];
                        platform_specific_handler.route_keyboard_grabs(
                            &mut single,
                            |id| window_manager.get(id).is_some(),
                        );

                        for (target_window, event) in single {
                            if let Some(id) = target_window {
                                if let Some(window) =
                                    window_manager.get_mut(id)
                                {
                                    clipboard.set_read_window(id);
                                    if ensure_window_interface(
                                        id,
                                        window,
                                        &program,
                                        &mut user_interfaces,
                                        &mut ui_caches,
                                        &mut clipboard,
                                    )
                                    .is_some()
                                    {
                                        let (ui_state, statuses) =
                                            user_interfaces
                                                .get_mut(&id)
                                                .expect("Get user interface")
                                                .update(
                                                    slice::from_ref(&event),
                                                    held.cursor,
                                                    &mut window.renderer,
                                                    &mut clipboard,
                                                    &mut messages,
                                                );
                                        let status = statuses
                                            .into_iter()
                                            .next()
                                            .unwrap_or(
                                                core::event::Status::Ignored,
                                            );
                                        if let Some(requested_size) = clipboard
                                            .requested_logical_size
                                            .lock()
                                            .unwrap()
                                            .take()
                                        {
                                            let requested_physical_size: PhysicalSize<u32> =
                                                winit::dpi::PhysicalSize::new(
                                                    (requested_size.width
                                                        as f64
                                                        * window
                                                            .state
                                                            .scale_factor())
                                                    .ceil()
                                                        as u32,
                                                    (requested_size.height
                                                        as f64
                                                        * window
                                                            .state
                                                            .scale_factor())
                                                    .ceil()
                                                        as u32,
                                                );
                                            let physical_size =
                                                window.state.physical_size();
                                            if requested_physical_size.width
                                                != physical_size.width
                                                || requested_physical_size
                                                    .height
                                                    != physical_size.height
                                            {
                                                window.resize_enabled = true;
                                                let s = winit::dpi::Size::Physical(
                                                    requested_physical_size,
                                                );
                                                _ = window
                                                    .raw
                                                    .request_surface_size(s);
                                                window
                                                    .raw
                                                    .set_min_surface_size(Some(
                                                        s,
                                                    ));
                                                window
                                                    .raw
                                                    .set_max_surface_size(Some(
                                                        s,
                                                    ));
                                                let _ = window.state.update(
                                                    &program,
                                                    window.raw.as_ref(),
                                                    &WindowEvent::SurfaceResized(
                                                        requested_physical_size,
                                                    ),
                                                );
                                                window.state.synchronize(
                                                    &program,
                                                    id,
                                                    window.raw.as_ref(),
                                                );
                                                window.request_redraw(
                                                    core::window::RedrawRequest::NextFrame,
                                                );
                                            }
                                        }
                                        #[cfg(
                                            feature = "unconditional-rendering"
                                        )]
                                        window.request_redraw(
                                            core::window::RedrawRequest::NextFrame,
                                        );
                                        match ui_state {
                                            user_interface::State::Updated {
                                                redraw_request: _redraw_request,
                                                mouse_interaction,
                                                ..
                                            } => {
                                                let mouse_changed = window
                                                    .mouse_interaction
                                                    != mouse_interaction;
                                                window.update_mouse(
                                                    mouse_interaction,
                                                );
                                                if mouse_changed {
                                                    window.request_redraw(
                                                        core::window::RedrawRequest::NextFrame,
                                                    );
                                                }
                                                #[cfg(not(
                                                    feature = "unconditional-rendering"
                                                ))]
                                                window.request_redraw(
                                                    _redraw_request,
                                                );
                                            }
                                            user_interface::State::Outdated => {
                                                uis_stale = true;
                                            }
                                        }
                                        runtime.broadcast(
                                            subscription::Event::Interaction {
                                                window: id,
                                                event,
                                                status,
                                            },
                                        );
                                    }
                                }
                            } else if !matches!(
                                event,
                                core::Event::Keyboard(_)
                                    | core::Event::Touch(_)
                                    | core::Event::Mouse(_)
                            ) {
                                runtime.broadcast(
                                    subscription::Event::Interaction {
                                        window: window::Id::NONE,
                                        event,
                                        status: core::event::Status::Ignored,
                                    },
                                );
                            }
                        }
                    }

                    if input_hold.is_empty() {
                        input_hold.retain_windows(|id| {
                            window_manager.get(id).is_some()
                        });
                        for (id, window) in window_manager.iter_mut() {
                            input_hold.track_cursor(id, window.state.cursor());
                        }
                    }
                    if replayed_any {
                        for (_id, window) in window_manager.iter_mut() {
                            window.request_frame();
                        }
                    }
                }

                window_manager.request_due_redraws(Instant::now());
                window_manager.input_handled();
                if let Some(redraw_at) =
                    recovery.sooner(window_manager.redraw_at())
                {
                    let _ = control_sender.start_send(Control::ChangeFlow(
                        ControlFlow::WaitUntil(redraw_at),
                    ));
                } else {
                    let _ = control_sender
                        .start_send(Control::ChangeFlow(ControlFlow::Wait));
                }
            }
            Event::Exit => {
                break;
            }
            Event::ClipboardReadCompleted { window, failed } => {
                if let Some(id) = window {
                    let Some(target) = window_manager.get_mut(id) else {
                        continue;
                    };
                    target.request_draw();
                }
                if failed {
                    runtime.broadcast(subscription::Event::Interaction {
                        window: window.unwrap_or(window::Id::NONE),
                        event: core::Event::ClipboardReadFailed,
                        status: core::event::Status::Ignored,
                    });
                }
            }
            Event::WindowHidden { id, hidden } => {
                if let Some(window) = window_manager.get_mut(id) {
                    log::debug!(
                        target: "iced::winit::visibility",
                        "window {id:?} hidden={hidden}"
                    );
                    if window.visibility.set_hidden(hidden) {
                        window.display_may_have_changed();
                        window.request_draw();
                    } else if window.visibility.skips_frames() {
                        window.pause_for_visibility();
                        // Such as one that X11 maps minimized or on another
                        // workspace.
                        if window.visibility.notifies_when_obscured() {
                            runtime::frame::presented(id);
                        }
                    }
                    if let Some(obscured) =
                        window.visibility.take_reported_obscured()
                    {
                        runtime.broadcast(subscription::Event::Interaction {
                            window: id,
                            event: core::Event::Window(
                                window::Event::Occluded(obscured),
                            ),
                            status: core::event::Status::Ignored,
                        });
                    }
                }
            }
            Event::WindowWmState { id, fill } => {
                if let Some(window) = window_manager.get_mut(id) {
                    if let Some(corner) =
                        window.restored_fullscreen.on_fill(fill)
                        && window
                            .raw
                            .current_monitor()
                            .and_then(|monitor| {
                                conversion::monitor_bounds(&monitor)
                            })
                            .is_some_and(|bounds| bounds.contains(corner))
                    {
                        window.raw.set_outer_position(
                            winit::dpi::LogicalPosition {
                                x: corner.x,
                                y: corner.y,
                            }
                            .into(),
                        );
                    }
                    runtime.broadcast(subscription::Event::Interaction {
                        window: id,
                        event: core::Event::Window(window::Event::StateChanged),
                        status: core::event::Status::Ignored,
                    });
                }
            }
            Event::Dnd(e) => {
                use winit::raw_window_handle::HasWindowHandle;

                log::trace!(target: "iced::winit::program", "Dnd event {:?}", e);

                match &e {
                    dnd::DndEvent::Offer(_, dnd::OfferEvent::Leave) => {
                        events.push((cur_dnd_surface, core::Event::Dnd(e)));
                        // XXX can't clear the dnd surface on leave because
                        // the data event comes after
                        // cur_dnd_surface = None;
                    }
                    dnd::DndEvent::Offer(
                        _,
                        dnd::OfferEvent::Enter { surface, .. },
                    ) => {
                        let window_handle = surface.0.window_handle().ok();
                        let window_id = window_manager.iter_mut().find_map(
                            |(id, window)| {
                                if window
                                    .raw
                                    .window_handle()
                                    .ok()
                                    .zip(window_handle)
                                    .map(|(a, b)| a == b)
                                    .unwrap_or_default()
                                {
                                    Some(id)
                                } else {
                                    None
                                }
                            },
                        );
                        cur_dnd_surface = window_id;
                        events.push((cur_dnd_surface, core::Event::Dnd(e)));
                    }
                    dnd::DndEvent::Offer(..) => {
                        events.push((cur_dnd_surface, core::Event::Dnd(e)));
                    }
                    dnd::DndEvent::Source(evt) => {
                        match evt {
                            dnd::SourceEvent::Finished
                            | dnd::SourceEvent::Cancelled => {
                                dnd_surface_id = None;
                                dnd_surface = None;
                            }
                            _ => {}
                        }
                        for w in window_manager.ids() {
                            events.push((Some(w), core::Event::Dnd(e.clone())));
                        }
                    }
                };
            }
            #[cfg(feature = "a11y")]
            Event::Accessibility(id, action_request) => {
                match action_request.action {
                    iced_accessibility::accesskit::Action::Focus => {
                        if let Some(window) = window_manager.get_mut(id)
                            && ensure_window_interface(
                                id,
                                window,
                                &program,
                                &mut user_interfaces,
                                &mut ui_caches,
                                &mut clipboard,
                            )
                            .is_some()
                            && let Some(interface) = user_interfaces.get_mut(&id)
                        {
                            let target = core::widget::Id::from(
                                action_request.target_node.0,
                            );
                            if visible_accessibility_target(
                                &interface
                                    .a11y_nodes(mouse::Cursor::Unavailable),
                                &target,
                            ) {
                                interface.operate(
                                    &window.renderer,
                                    &mut operation::focusable::focus::<()>(
                                        target,
                                    ),
                                );
                                window.request_frame();
                            }
                        }
                    }
                    _ => {}
                }
                events.push((Some(id), conversion::a11y(action_request)));
            }
            #[cfg(feature = "a11y")]
            Event::AccessibilityEnabled(id, enabled) => {
                if enabled {
                    a11y_enabled.insert(id);
                    if let Some(window) = window_manager.get_mut(id) {
                        window.request_draw();
                    }
                } else {
                    a11y_enabled.remove(&id);
                }
            }
            Event::PlatformSpecific(e) => {
                crate::platform_specific::handle_event(
                    e,
                    &mut events,
                    &mut platform_specific_handler,
                    &program,
                    &mut compositor,
                    &mut window_manager,
                    &mut user_interfaces,
                    &mut clipboard,
                    CreateCompositor {
                        proxy: &proxy,
                        display_handle: &display_handle,
                        graphics_settings: &graphics_settings,
                        default_fonts: &default_fonts,
                        backend: None,
                        runtime: &mut runtime,
                    },
                )
                .await;
            }
            Event::StartDnd => {
                let compositor = match compositor.as_mut() {
                    Some(c) => c,
                    None => {
                        log::error!("No compositor for DnD");
                        continue;
                    }
                };
                let queued = clipboard.get_queued();
                for crate::clipboard::StartDnd {
                    internal,
                    source_surface,
                    icon_surface,
                    content,
                    actions,
                } in queued
                {
                    let Some(window_id) = source_surface.and_then(|source| {
                        match source {
                            core::clipboard::DndSource::Surface(s) => {
                                log::trace!("start_dnd: using explicit surface {:?}", s);
                                Some(s)
                            }
                            core::clipboard::DndSource::Widget(w) => {
                                log::trace!("start_dnd: searching for widget {:?}", w);
                                // if there is only one window, use the single id instead of wasting time searching
                                let result = if user_interfaces.len() + ui_caches.len() == 1 {
                                    user_interfaces
                                        .keys()
                                        .chain(ui_caches.keys())
                                        .next()
                                        .cloned()
                                } else {
                                    ensure_all_window_interfaces(
                                        &program,
                                        &mut window_manager,
                                        &mut user_interfaces,
                                        &mut ui_caches,
                                        &mut clipboard,
                                    );
                                    user_interfaces.iter_mut().find_map(|(ui_id, ui)| {
                                        let Some(ui_renderer) = window_manager
                                            .get_mut(ui_id.clone())
                                            .map(|w| &w.renderer)
                                        else {
                                            return None;
                                        };

                                        let operation: Box<dyn operation::Operation<()>> =
                                            Box::new(operation::map(
                                                Box::new(operation::search_id::search_id(
                                                    w.clone(),
                                                )),
                                                |_| {},
                                            ));
                                        let mut current_operation = Some(operation);

                                        while let Some(mut operation) = current_operation.take() {
                                            ui.operate(ui_renderer, operation.as_mut());

                                            match operation.finish() {
                                                operation::Outcome::None => {}
                                                operation::Outcome::Some(()) => {
                                                    return Some(ui_id.clone());
                                                }
                                                operation::Outcome::Chain(next) => {
                                                    current_operation = Some(next);
                                                }
                                            }
                                        }
                                        None
                                    })
                                };

                                // search windows for widget with operation
                                if result.is_none() {
                                    log::warn!(
                                        "start_dnd: widget {:?} not found; drag will fail",
                                        w
                                    );
                                }
                                result
                            }
                        }
                    }) else {
                        eprintln!("No source surface");
                        continue;
                    };

                    let Some(window) = window_manager.get_mut(window_id) else {
                        eprintln!("No window");
                        continue;
                    };

                    let state = &window.state;
                    let mut dnd_buffer = None;
                    let icon_surface = icon_surface.map(|i| {
                        let mut icon_surface =
                            i.downcast::<P::Theme, P::Renderer>();

                        let mut renderer = compositor.create_renderer();

                        let lim = core::layout::Limits::new(
                            Size::new(1., 1.),
                            Size::new(
                                state.viewport().physical_width() as f32,
                                state.viewport().physical_height() as f32,
                            ),
                        );

                        let mut tree = core::widget::Tree {
                            id: icon_surface.element.as_widget().id(),
                            tag: icon_surface.element.as_widget().tag(),
                            state: icon_surface.state,
                            children: icon_surface
                                .element
                                .as_widget()
                                .children(),
                            isolated_named: false,
                        };

                        let size = icon_surface
                            .element
                            .as_widget_mut()
                            .layout(&mut tree, &renderer, &lim);
                        icon_surface.element.as_widget_mut().diff(&mut tree);

                        let size = lim.resolve(
                            core::Length::Shrink,
                            core::Length::Shrink,
                            size.size(),
                        );
                        let viewport =
                            iced_graphics::Viewport::with_logical_size(
                                size,
                                state.viewport().scale_factor(),
                            );

                        let mut ui = UserInterface::build(
                            icon_surface.element,
                            size,
                            user_interface::Cache::default(),
                            &mut renderer,
                        );
                        _ = ui.draw(
                            &mut renderer,
                            state.theme(),
                            &renderer::Style {
                                icon_color: state.icon_color(),
                                text_color: state.text_color(),
                                scale_factor: state.scale_factor(),
                            },
                            Default::default(),
                        );
                        let mut bytes = compositor.screenshot(
                            &mut renderer,
                            &viewport,
                            core::Color::TRANSPARENT,
                        );
                        for pix in bytes.chunks_exact_mut(4) {
                            // rgba -> argb little endian
                            pix.swap(0, 2);
                        }
                        // update subsurfaces
                        if let Some(surface) =
                            platform_specific_handler.create_surface()
                        {
                            // TODO Remove id
                            let id = window::Id::unique();
                            platform_specific_handler
                                .update_subsurfaces(id, &surface);
                            let surface = Arc::new(surface);
                            dnd_surface = Some(surface.clone());
                            dnd_surface_id = Some(id);
                            dnd_buffer = Some((
                                viewport.physical_size(),
                                state.scale_factor(),
                                bytes,
                                icon_surface.offset,
                            ));
                            dnd::Icon::Surface(dnd::DndSurface(surface))
                        } else {
                            platform_specific_handler.clear_subsurface_list();
                            dnd::Icon::Buffer {
                                data: Arc::new(bytes),
                                width: viewport.physical_width(),
                                height: viewport.physical_height(),
                                transparent: true,
                            }
                        }
                    });

                    clipboard.start_dnd_winit(
                        internal,
                        DndSurface(Arc::new(Box::new(window.raw.clone()))),
                        icon_surface,
                        content,
                        actions,
                    );

                    // This needs to be after `wl_data_device::start_drag` for the offset to have an effect
                    if let (Some(surface), Some((size, scale, bytes, offset))) =
                        (dnd_surface.as_ref(), dnd_buffer)
                    {
                        platform_specific_handler.update_surface_shm(
                            &surface,
                            size.width,
                            size.height,
                            scale,
                            &bytes,
                            offset,
                        );
                    }
                }
            }
            #[cfg(feature = "a11y")]
            Event::A11yClosed(window_id) => {
                a11y_enabled.remove(&window_id);
                a11y_roots.remove(&window_id);
            }
            #[cfg(feature = "a11y")]
            Event::A11yAdapter(window_id, root) => {
                a11y_roots.insert(window_id, root);
                if let Some(window) = window_manager.get_mut(window_id) {
                    window.state.set_a11y_ready(true);
                }
            }
            _ => {}
        }
    }

    let _ = ManuallyDrop::into_inner(user_interfaces);
}

struct CreateCompositor<'a, P: Program> {
    proxy: &'a Proxy<<P as Program>::Message>,
    display_handle: &'a winit::event_loop::OwnedDisplayHandle,
    graphics_settings: &'a iced_graphics::Settings,
    default_fonts: &'a [Cow<'static, [u8]>],
    /// The backend to use, or `None` for the first that works.
    backend: Option<&'static str>,
    runtime: &'a mut Runtime<
        <P as Program>::Executor,
        Proxy<<P as Program>::Message>,
        Action<<P as Program>::Message>,
    >,
}

async fn create_compositor<'a, P>(
    window: Arc<dyn winit::window::Window + 'static>,
    CreateCompositor {
        proxy,
        display_handle,
        graphics_settings,
        default_fonts,
        backend,
        runtime,
    }: CreateCompositor<'a, P>,
) -> Result<
    <<P as Program>::Renderer as compositor::Default>::Compositor,
    iced_graphics::Error,
>
where
    P: Program,
{
    let (compositor_sender, compositor_receiver) = oneshot::channel();

    let create_compositor = {
        let display_handle = display_handle.clone();
        let proxy = proxy.clone();
        let graphics_settings = (*graphics_settings).clone();
        let window = window.clone();
        let default_fonts = default_fonts.to_vec();

        async move {
            let shell = Shell::new(proxy.clone());

            let mut compositor =
                <P::Renderer as compositor::Default>::Compositor::with_backend(
                    graphics_settings,
                    display_handle,
                    window,
                    shell,
                    backend,
                )
                .await;

            if let Ok(compositor) = &mut compositor {
                for font in default_fonts {
                    compositor.load_font(font.clone());
                }
            }

            compositor_sender
                .send(compositor)
                .ok()
                .expect("Send compositor");

            // HACK! Send a proxy event on completion to trigger
            // a runtime re-poll
            // TODO: Send compositor through proxy (?)
            {
                let (sender, _receiver) = oneshot::channel();

                proxy.send_action(Action::Window(
                    runtime::window::Action::GetLatest(sender),
                ));
            }
        }
    };

    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(create_compositor);

    #[cfg(not(target_arch = "wasm32"))]
    runtime.block_on(create_compositor);

    compositor_receiver.await.expect("Wait for compositor")
}

/// Builds a window's [`UserInterface`] for the [`Program`].
fn build_user_interface<'a, P: Program>(
    program: &'a program::Instance<P>,
    cache: user_interface::Cache,
    renderer: &mut P::Renderer,
    size: Size,
    id: window::Id,
    raw: Arc<dyn winit::window::Window>,
    dnd_rectangles_cache: &mut dnd_cache::DndRectanglesCache,
    clipboard: &mut Clipboard,
) -> UserInterface<'a, P::Message, P::Theme, P::Renderer>
where
    P::Theme: theme::Base,
{
    let view_span = debug::view(id);
    let view = program.view(id);
    view_span.finish();

    let layout_span = debug::layout(id);
    let user_interface = UserInterface::build(view, size, cache, renderer);
    layout_span.finish();

    if clipboard.window_id().is_some() {
        let dnd_rectangles = user_interface
            .dnd_rectangles(dnd_rectangles_cache.capacity(), renderer);
        if let Some(rectangles) =
            dnd_rectangles_cache.update(dnd_rectangles.into_native_rectangles())
        {
            clipboard.register_dnd_destination(
                DndSurface(Arc::new(Box::new(raw.clone()))),
                rectangles,
            );
        }
    }

    user_interface
}

fn update<P: Program, E: Executor>(
    program: &mut program::Instance<P>,
    runtime: &mut Runtime<E, Proxy<P::Message>, Action<P::Message>>,
    messages: &mut Vec<P::Message>,
) -> Vec<Action<P::Message>>
where
    P::Theme: theme::Base,
{
    use futures::futures;

    let mut actions = Vec::new();

    for message in messages.drain(..) {
        let task = runtime.enter(|| program.update(message));

        if let Some(mut stream) = runtime::task::into_stream(task) {
            let waker = futures::task::noop_waker_ref();
            let mut context = futures::task::Context::from_waker(waker);

            // Run immediately available actions synchronously (e.g. widget operations)
            loop {
                match runtime.enter(|| stream.poll_next_unpin(&mut context)) {
                    futures::task::Poll::Ready(Some(action)) => {
                        actions.push(action);
                    }
                    futures::task::Poll::Ready(None) => {
                        break;
                    }
                    futures::task::Poll::Pending => {
                        runtime.run(stream);
                        break;
                    }
                }
            }
        }
    }

    let subscription = runtime.enter(|| program.subscription());
    let recipes = subscription::into_recipes(subscription.map(Action::Output));

    runtime.track(recipes);

    actions
}

fn run_action<'a, P, C>(
    action: Action<P::Message>,
    program: &'a program::Instance<P>,
    runtime: &mut Runtime<P::Executor, Proxy<P::Message>, Action<P::Message>>,
    compositor: &mut Option<C>,
    events: &mut Vec<(Option<window::Id>, core::Event)>,
    messages: &mut Vec<P::Message>,
    clipboard: &mut Clipboard,
    control_sender: &mut mpsc::UnboundedSender<Control>,
    interfaces: &mut FxHashMap<
        window::Id,
        UserInterface<'a, P::Message, P::Theme, P::Renderer>,
    >,
    window_manager: &mut WindowManager<P, C>,
    ui_caches: &mut FxHashMap<window::Id, user_interface::Cache>,
    is_window_opening: &mut bool,
    system_theme: &mut theme::Mode,
    platform_specific: &mut crate::platform_specific::PlatformSpecific,
    dnd_surface: &mut Option<
        Arc<Box<dyn HasWindowHandle + Send + Sync + 'static>>,
    >,
    dnd_surface_id: &mut Option<window::Id>,
    x11_visibility: &mut x11_visibility::Watcher,
    is_daemon: bool,
) -> bool
where
    P: Program,
    C: Compositor<Renderer = P::Renderer> + 'static,
    P::Theme: theme::Base,
{
    use crate::runtime::clipboard;
    use crate::runtime::window;

    match action {
        Action::Output(message) => {
            messages.push(message);
        }
        Action::Clipboard(action) => match action {
            clipboard::Action::Read { target, channel } => {
                clipboard.read_text(target, None, move |result| {
                    let _ = channel.send(result);
                });
            }
            clipboard::Action::Write { target, contents } => {
                clipboard.write(target, contents);
            }
            clipboard::Action::WriteIf {
                contents,
                is_current,
                written,
            } => {
                if is_current() {
                    match written {
                        Some(written) => {
                            clipboard.write_result(contents, move |result| {
                                let _ = written.send(result);
                            });
                        }
                        None => clipboard
                            .write(core::clipboard::Kind::Standard, contents),
                    }
                }
            }
            clipboard::Action::WriteData(contents, kind) => {
                clipboard.write_data(kind, ClipboardStoreData(contents))
            }
            clipboard::Action::WriteDataIf {
                contents,
                is_current,
                written,
            } => {
                if is_current() {
                    let contents = ClipboardStoreData(contents);
                    match written {
                        Some(written) => clipboard.write_data_result(
                            contents,
                            move |result| {
                                let _ = written.send(result);
                            },
                        ),
                        None => clipboard.write_data(
                            core::clipboard::Kind::Standard,
                            contents,
                        ),
                    }
                }
            }
            clipboard::Action::ReadData(allowed, tx, kind) => {
                clipboard.read_data(kind, allowed, move |result| {
                    let _ = tx.send(result);
                });
            }
        },
        Action::Window(action) => match action {
            window::Action::Open(id, settings, channel) => {
                let monitor = window_manager.last_monitor();

                control_sender
                    .start_send(Control::CreateWindow {
                        id,
                        settings,
                        title: program.title(id),
                        scale_factor: program.scale_factor(id),
                        monitor,
                        on_open: channel,
                    })
                    .expect("Send control action");

                *is_window_opening = true;
            }
            window::Action::Close(id) => {
                let _ = ui_caches.remove(&id);
                let _ = interfaces.remove(&id);
                x11_visibility.unwatch(id);
                #[cfg(feature = "a11y")]
                {
                    _ = control_sender.start_send(Control::Cleanup(id)).ok();
                }
                let proxy = clipboard.proxy();
                #[cfg(wayland_platform)]
                platform_specific
                    .send_wayland(platform_specific::Action::RemoveWindow(id));
                if let Some(window) = window_manager.remove(id) {
                    clipboard.register_dnd_destination(
                        DndSurface(Arc::new(Box::new(window.raw.clone()))),
                        Vec::new(),
                    );
                    if clipboard.window_id() == Some(window.raw.id()) {
                        *clipboard = window_manager
                            .first()
                            .map(|window| window.raw.clone())
                            .zip(proxy.clone())
                            .map(|(w, proxy)| {
                                Clipboard::connect(
                                    w,
                                    crate::clipboard::ControlSender {
                                        sender: control_sender.clone(),
                                        proxy,
                                    },
                                )
                            })
                            .unwrap_or_else(Clipboard::unconnected);
                        for (_, remaining) in window_manager.iter_mut() {
                            remaining.dnd_rectangles_cache.clear();
                        }
                    }

                    events.push((
                        Some(id),
                        core::Event::Window(core::window::Event::Closed),
                    ));
                }

                if window_manager.is_empty() && !is_daemon {
                    recovery::discard(compositor.take());
                }
            }
            window::Action::GetOldest(channel) => {
                let id =
                    window_manager.iter_mut().next().map(|(id, _window)| id);

                let _ = channel.send(id);
            }
            window::Action::GetLatest(channel) => {
                let id =
                    window_manager.iter_mut().last().map(|(id, _window)| id);

                let _ = channel.send(id);
            }
            window::Action::Drag(id) => {
                if let Some(window) = window_manager.get_mut(id) {
                    let _ = window.raw.drag_window();
                }
            }
            window::Action::DragResize(id, direction) => {
                if let Some(window) = window_manager.get_mut(id) {
                    let _ = window.raw.drag_resize_window(
                        conversion::resize_direction(direction),
                    );
                }
            }
            window::Action::Resize(id, size) => {
                if let Some(window) = window_manager.get_mut(id) {
                    let _ = window.raw.request_surface_size(
                        winit::dpi::LogicalSize {
                            width: size.width,
                            height: size.height,
                        }
                        .into(),
                    );
                }
            }
            window::Action::SetMinSize(id, size) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.raw.set_min_surface_size(size.map(|size| {
                        winit::dpi::LogicalSize {
                            width: size.width,
                            height: size.height,
                        }
                        .into()
                    }));
                }
            }
            window::Action::SetMaxSize(id, size) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.raw.set_max_surface_size(size.map(|size| {
                        winit::dpi::LogicalSize {
                            width: size.width,
                            height: size.height,
                        }
                        .into()
                    }));
                }
            }
            window::Action::SetResizeIncrements(id, increments) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.raw.set_surface_resize_increments(increments.map(
                        |size| {
                            winit::dpi::LogicalSize {
                                width: size.width,
                                height: size.height,
                            }
                            .into()
                        },
                    ));
                }
            }
            window::Action::SetResizable(id, resizable) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.raw.set_resizable(resizable);
                }
            }
            window::Action::GetSize(id, channel) => {
                if let Some(window) = window_manager.get_mut(id) {
                    let size = window.logical_size();
                    let _ = channel.send(Size::new(size.width, size.height));
                }
            }
            window::Action::GetMaximized(id, channel) => {
                if let Some(window) = window_manager.get_mut(id) {
                    let _ = channel.send(window.raw.is_maximized());
                }
            }
            window::Action::Maximize(id, maximized) => {
                if let Some(window) = window_manager.get_mut(id) {
                    if window.visibility.is_withheld()
                        && platform_specific::is_x11()
                    {
                        window.maximize_when_shown = maximized;
                    } else {
                        window.raw.set_maximized(maximized);
                    }
                }
            }
            window::Action::GetMinimized(id, channel) => {
                if let Some(window) = window_manager.get_mut(id) {
                    let _ = channel.send(window.raw.is_minimized());
                }
            }
            window::Action::Minimize(id, minimized) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.raw.set_minimized(minimized);
                }
            }
            window::Action::GetPosition(id, channel) => {
                if let Some(window) = window_manager.get(id) {
                    let position = window
                        .raw
                        .outer_position()
                        .map(|position: PhysicalPosition<i32>| {
                            let position = position
                                .to_logical::<f32>(window.raw.scale_factor());

                            Point::new(position.x, position.y)
                        })
                        .ok();

                    let _ = channel.send(position);
                }
            }
            window::Action::GetScaleFactor(id, channel) => {
                if let Some(window) = window_manager.get_mut(id) {
                    let scale_factor = window.raw.scale_factor();

                    let _ = channel.send(scale_factor as f32);
                }
            }
            window::Action::Move(id, position) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.restored_fullscreen.clear();
                    window.raw.set_outer_position(
                        winit::dpi::LogicalPosition {
                            x: position.x,
                            y: position.y,
                        }
                        .into(),
                    );
                }
            }
            window::Action::SetMode(id, mode) => {
                if let Some(window) = window_manager.get_mut(id) {
                    if !conversion::visible(mode) {
                        window.visibility.hide();
                        window.raw.set_visible(false);
                    } else if window.visibility.show() {
                        window.request_draw();
                    } else {
                        window.raw.set_visible(true);
                    }
                    window.raw.set_fullscreen(conversion::fullscreen(
                        window.raw.current_monitor(),
                        mode,
                    ));
                }
            }
            window::Action::SetIcon(id, icon) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.raw.set_window_icon(conversion::icon(icon));
                }
            }
            window::Action::GetMode(id, channel) => {
                if let Some(window) = window_manager.get_mut(id) {
                    if window.raw.is_visible().unwrap_or(true) {
                        x11_visibility.answer_mode(
                            id,
                            conversion::mode(window.raw.fullscreen()),
                            channel,
                        );
                    } else {
                        let _ = channel.send(core::window::Mode::Hidden);
                    }
                }
            }
            window::Action::ToggleMaximize(id) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.raw.set_maximized(!window.raw.is_maximized());
                }
            }
            window::Action::ToggleDecorations(id) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.raw.set_decorations(!window.raw.is_decorated());
                }
            }
            window::Action::RequestUserAttention(id, attention_type) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.raw.request_user_attention(
                        attention_type.map(conversion::user_attention),
                    );
                }
            }
            window::Action::GainFocus(id) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.raw.focus_window();
                }
            }
            window::Action::SetLevel(id, level) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window
                        .raw
                        .set_window_level(conversion::window_level(level));
                }
            }
            window::Action::ShowSystemMenu(id) => {
                if let Some(window) = window_manager.get_mut(id)
                    && let mouse::Cursor::Available(point) =
                        window.state.cursor()
                {
                    window.raw.show_window_menu(
                        winit::dpi::LogicalPosition {
                            x: point.x,
                            y: point.y,
                        }
                        .into(),
                    );
                }
            }
            window::Action::GetRawId(id, channel) => {
                if let Some(window) = window_manager.get_mut(id) {
                    let _ = channel.send(window.raw.id().into_raw() as u64); // TODO make these types match?
                }
            }
            window::Action::Run(id, f) => {
                if let Some(window) = window_manager.get_mut(id) {
                    f(window);
                }
            }
            window::Action::Screenshot(id, channel) => {
                if let Some(window) = window_manager.get_mut(id)
                    && let Some(compositor) = compositor
                {
                    let bytes = compositor.screenshot(
                        &mut window.renderer,
                        window.state.viewport(),
                        window.state.background_color(),
                    );

                    let _ = channel.send(core::window::Screenshot::new(
                        bytes,
                        window.state.physical_size(),
                        window.state.scale_factor() as f32,
                    ));
                }
            }
            window::Action::EnableMousePassthrough(id) => {
                if let Some(window) = window_manager.get_mut(id) {
                    let _ = window.raw.set_cursor_hittest(false);
                }
            }
            window::Action::DisableMousePassthrough(id) => {
                if let Some(window) = window_manager.get_mut(id) {
                    let _ = window.raw.set_cursor_hittest(true);
                }
            }
            window::Action::GetMonitorSize(id, channel) => {
                if let Some(window) = window_manager.get(id) {
                    let size = window
                        .raw
                        .current_monitor()
                        .and_then(|m| m.current_video_mode())
                        .map(|monitor| {
                            let scale = window.state.scale_factor();
                            let size =
                                monitor.size().to_logical(f64::from(scale));

                            Size::new(size.width, size.height)
                        });

                    let _ = channel.send(size);
                }
            }
            window::Action::SetAllowAutomaticTabbing(enabled) => {
                control_sender
                    .start_send(Control::SetAutomaticWindowTabbing(enabled))
                    .expect("Send control action");
            }
            window::Action::RedrawAll => {
                for (_id, window) in window_manager.iter_mut() {
                    window.request_draw();
                }
            }
            window::Action::RelayoutAll => {
                for (id, window) in window_manager.iter_mut() {
                    if window.visibility.skips_frames() {
                        if let Some(ui) = interfaces.remove(&id) {
                            let _ = ui_caches.insert(id, ui.into_cache());
                        }
                        window.needs_draw = true;
                        continue;
                    }
                    if let Some(ui) = interfaces.remove(&id) {
                        let _ = interfaces.insert(
                            id,
                            ui.relayout(
                                window.state.logical_size(),
                                &mut window.renderer,
                            ),
                        );
                    } else {
                        let _ = ensure_window_interface(
                            id,
                            window,
                            program,
                            interfaces,
                            ui_caches,
                            clipboard,
                        );
                    }

                    window.request_frame();
                }
            }
            window::Action::EnableBlur(id) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.raw.set_blur(true);
                }
            }
            window::Action::DisableBlur(id) => {
                if let Some(window) = window_manager.get_mut(id) {
                    window.raw.set_blur(false);
                }
            }
            window::Action::RunWithHandle(id, f) => {
                use window::raw_window_handle::HasWindowHandle;

                if let Some(handle) = window_manager
                    .get_mut(id)
                    .and_then(|window| window.raw.window_handle().ok())
                {
                    f(handle);
                }
            }
        },
        Action::System(action) => match action {
            system::Action::GetInformation(_channel) => {
                #[cfg(feature = "sysinfo")]
                {
                    if let Some(compositor) = compositor {
                        let graphics_info = compositor.information();

                        let _ = std::thread::spawn(move || {
                            let information = system_information(graphics_info);

                            let _ = _channel.send(information);
                        });
                    }
                }
            }
            system::Action::GetTheme(channel) => {
                let _ = channel.send(*system_theme);
            }
            system::Action::NotifyTheme(mode) => {
                if mode != *system_theme {
                    *system_theme = mode;

                    runtime.broadcast(subscription::Event::SystemThemeChanged(
                        mode,
                    ));
                }

                let Some(theme) = conversion::window_theme(mode) else {
                    return false;
                };

                for (_id, window) in window_manager.iter_mut() {
                    if window.state.update(
                        program,
                        window.raw.as_ref(),
                        &winit::event::WindowEvent::ThemeChanged(theme),
                    ) {
                        window.request_draw();
                    }
                }
            }
        },
        Action::Widget(operation) => {
            ensure_all_window_interfaces(
                program,
                window_manager,
                interfaces,
                ui_caches,
                clipboard,
            );
            let mut current_operation = Some(operation);

            while let Some(mut operation) = current_operation.take() {
                for (id, ui) in interfaces.iter_mut() {
                    if let Some(window) = window_manager.get_mut(*id) {
                        ui.operate(&window.renderer, operation.as_mut());
                    }
                }

                match operation.finish() {
                    operation::Outcome::None => {}
                    operation::Outcome::Some(()) => {}
                    operation::Outcome::Chain(next) => {
                        current_operation = Some(next);
                    }
                }
            }
        }
        Action::Image(action) => match action {
            image::Action::Allocate(handle, sender) => {
                use core::Renderer as _;

                // TODO: Shared image cache in compositor
                if let Some((_id, window)) = window_manager.iter_mut().next() {
                    window.renderer.allocate_image(
                        &handle,
                        move |allocation| {
                            let _ = sender.send(allocation);
                        },
                    );
                }
            }
        },
        Action::LoadFont { bytes, channel } => {
            if let Some(compositor) = compositor {
                // TODO: Error handling (?)
                compositor.load_font(bytes.clone());

                let _ = channel.send(Ok(()));
            }
        }
        Action::Reload => {
            for (id, window) in window_manager.iter_mut() {
                let defer = window.visibility.skips_frames();
                if defer {
                    window.needs_draw = true;
                }
                if visibility::reload_interface(
                    id,
                    defer,
                    interfaces,
                    ui_caches,
                    UserInterface::into_cache,
                    |cache| {
                        window.state.synchronize(
                            program,
                            id,
                            window.raw.as_ref(),
                        );
                        let size = window.logical_size();
                        build_user_interface(
                            program,
                            cache,
                            &mut window.renderer,
                            size,
                            id,
                            window.raw.clone(),
                            &mut window.dnd_rectangles_cache,
                            clipboard,
                        )
                    },
                ) {
                    window.request_frame();
                }
            }
        }
        Action::Exit => {
            control_sender
                .start_send(Control::Exit)
                .expect("Send control action");
            return true;
        }
        Action::Dnd(a) => match a {
            iced_runtime::dnd::DndAction::RegisterDndDestination {
                surface,
                rectangles,
            } => {
                clipboard.register_dnd_destination(surface, rectangles);
                for (_, window) in window_manager.iter_mut() {
                    window.dnd_rectangles_cache.clear();
                }
            }
            iced_runtime::dnd::DndAction::EndDnd => {
                clipboard.end_dnd();
                *dnd_surface = None;
                if let Some(id) = dnd_surface_id.take() {
                    platform_specific.retain_subsurfaces(|other| other != id);
                }
            }
            iced_runtime::dnd::DndAction::PeekDnd(m, channel) => {
                let data = clipboard.peek_dnd(m);
                _ = channel.send(data);
            }
            iced_runtime::dnd::DndAction::SetAction(a) => {
                clipboard.set_action(a);
            }
        },
        Action::PlatformSpecific(a) => {
            platform_specific.send_action(a);
        }
    }
    false
}

/// Materializes one window's deferred [`UserInterface`] when an application
/// update left it parked. Returns `Some(true)` if freshly built,
/// `Some(false)` if already present, or `None` if neither map owns `id`.
fn ensure_window_interface<'a, P: Program, C>(
    id: window::Id,
    window: &mut window::Window<P, C>,
    program: &'a program::Instance<P>,
    user_interfaces: &mut FxHashMap<
        window::Id,
        UserInterface<'a, P::Message, P::Theme, P::Renderer>,
    >,
    ui_caches: &mut FxHashMap<window::Id, user_interface::Cache>,
    clipboard: &mut Clipboard,
) -> Option<bool>
where
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    visibility::ensure_interface_built(id, user_interfaces, ui_caches, |cache| {
        window.state.synchronize(program, id, window.raw.as_ref());
        build_user_interface(
            program,
            cache,
            &mut window.renderer,
            window.state.logical_size(),
            id,
            window.raw.clone(),
            &mut window.dnd_rectangles_cache,
            clipboard,
        )
    })
}

/// Materializes every deferred [`UserInterface`] before a cross-window
/// operation (such as [`Action::Widget`]) runs.
fn ensure_all_window_interfaces<'a, P: Program, C>(
    program: &'a program::Instance<P>,
    window_manager: &mut WindowManager<P, C>,
    user_interfaces: &mut FxHashMap<
        window::Id,
        UserInterface<'a, P::Message, P::Theme, P::Renderer>,
    >,
    ui_caches: &mut FxHashMap<window::Id, user_interface::Cache>,
    clipboard: &mut Clipboard,
) where
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    visibility::ensure_all_interfaces_built(
        user_interfaces,
        ui_caches,
        |id, cache| {
            let window = window_manager.get_mut(id)?;
            window.state.synchronize(program, id, window.raw.as_ref());
            Some(build_user_interface(
                program,
                cache,
                &mut window.renderer,
                window.state.logical_size(),
                id,
                window.raw.clone(),
                &mut window.dnd_rectangles_cache,
                clipboard,
            ))
        },
    );
}

/// Leaves each window's user interface to the frame that shows it, parking its
/// cache in `ui_caches` until then or until an operation or event needs its
/// widget tree. The windows that [`visibility::Visibility::defers_interface`]
/// excludes are built at once.
fn build_user_interfaces_with_deferral<'a, P: Program, C>(
    program: &'a program::Instance<P>,
    window_manager: &mut WindowManager<P, C>,
    mut cached_user_interfaces: FxHashMap<window::Id, user_interface::Cache>,
    ui_caches: &mut FxHashMap<window::Id, user_interface::Cache>,
    clipboard: &mut Clipboard,
) -> FxHashMap<window::Id, UserInterface<'a, P::Message, P::Theme, P::Renderer>>
where
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    for (id, window) in window_manager.iter_mut() {
        window.state.synchronize(program, id, window.raw.as_ref());
    }

    debug::theme_changed(|| {
        window_manager
            .first()
            .and_then(|window| theme::Base::palette(window.state.theme()))
    });

    visibility::rebuild_interfaces(
        cached_user_interfaces.drain(),
        ui_caches,
        |id, cache| {
            let Some(window) = window_manager.get_mut(id) else {
                return visibility::InterfaceDecision::Closed;
            };
            if window.visibility.defers_interface(window.resize_enabled) {
                window.needs_draw = true;
                visibility::InterfaceDecision::Deferred(cache)
            } else {
                visibility::InterfaceDecision::Built(build_user_interface(
                    program,
                    cache,
                    &mut window.renderer,
                    window.state.logical_size(),
                    id,
                    window.raw.clone(),
                    &mut window.dnd_rectangles_cache,
                    clipboard,
                ))
            }
        },
    )
}

/// Build the user interface for every window unconditionally.
pub fn build_user_interfaces<'a, P: Program, C>(
    program: &'a program::Instance<P>,
    window_manager: &mut WindowManager<P, C>,
    mut cached_user_interfaces: FxHashMap<window::Id, user_interface::Cache>,
    clipboard: &mut Clipboard,
) -> FxHashMap<window::Id, UserInterface<'a, P::Message, P::Theme, P::Renderer>>
where
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    for (id, window) in window_manager.iter_mut() {
        window.state.synchronize(program, id, window.raw.as_ref());
    }

    debug::theme_changed(|| {
        window_manager
            .first()
            .and_then(|window| theme::Base::palette(window.state.theme()))
    });

    cached_user_interfaces
        .drain()
        .filter_map(|(id, cache)| {
            let window = window_manager.get_mut(id)?;

            Some((
                id,
                build_user_interface(
                    program,
                    cache,
                    &mut window.renderer,
                    window.state.logical_size(),
                    id,
                    window.raw.clone(),
                    &mut window.dnd_rectangles_cache,
                    clipboard,
                ),
            ))
        })
        .collect()
}

/// Returns true if the provided event should cause a [`Program`] to
/// exit.
pub fn user_force_quit(
    event: &winit::event::WindowEvent,
    _modifiers: winit::keyboard::ModifiersState,
) -> bool {
    match event {
        #[cfg(target_os = "macos")]
        winit::event::WindowEvent::KeyboardInput {
            event:
                winit::event::KeyEvent {
                    logical_key: winit::keyboard::Key::Character(c),
                    state: winit::event::ElementState::Pressed,
                    ..
                },
            ..
        } if c == "q" && _modifiers.meta_key() => true,
        _ => false,
    }
}

#[cfg(feature = "sysinfo")]
fn system_information(
    graphics: compositor::Information,
) -> system::Information {
    use sysinfo::{Process, System};

    let mut system = System::new_all();
    system.refresh_all();

    let cpu_brand = system
        .cpus()
        .first()
        .map(|cpu| cpu.brand().to_string())
        .unwrap_or_default();

    let memory_used = sysinfo::get_current_pid()
        .and_then(|pid| system.process(pid).ok_or("Process not found"))
        .map(Process::memory)
        .ok();

    system::Information {
        system_name: System::name(),
        system_kernel: System::kernel_version(),
        system_version: System::long_os_version(),
        system_short_version: System::os_version(),
        cpu_brand,
        cpu_cores: system.physical_core_count(),
        memory_total: system.total_memory(),
        memory_used,
        graphics_adapter: graphics.adapter,
        graphics_backend: graphics.backend,
    }
}

/// The control flow to adopt when `requested` arrives while `current` is in
/// effect, or `None` to keep `current`.
///
/// An earlier pending deadline wins over a later one, and a pending deadline
/// survives a request to wait indefinitely. A deadline that has already
/// passed is not pending, though: keeping it over a later request leaves the
/// event loop polling with a zero timeout until that later deadline, which is
/// a busy loop for the whole interval between two timed redraws.
fn merged_control_flow(
    current: winit::event_loop::ControlFlow,
    requested: winit::event_loop::ControlFlow,
    now: Instant,
) -> Option<winit::event_loop::ControlFlow> {
    use winit::event_loop::ControlFlow;

    match (current, requested) {
        (ControlFlow::WaitUntil(current), ControlFlow::WaitUntil(new))
            if current < new && current > now =>
        {
            None
        }
        (ControlFlow::WaitUntil(target), ControlFlow::Wait) if target > now => {
            None
        }
        _ => Some(requested),
    }
}

#[cfg(test)]
mod control_flow_tests {
    use super::*;
    use std::time::Duration;
    use winit::event_loop::ControlFlow;

    #[test]
    fn an_elapsed_deadline_yields_to_a_later_one() {
        let now = Instant::now();
        let elapsed = now - Duration::from_millis(5);
        let later = now + Duration::from_millis(100);
        assert_eq!(
            merged_control_flow(
                ControlFlow::WaitUntil(elapsed),
                ControlFlow::WaitUntil(later),
                now
            ),
            Some(ControlFlow::WaitUntil(later))
        );
    }

    #[test]
    fn a_pending_deadline_keeps_its_place() {
        let now = Instant::now();
        let soon = now + Duration::from_millis(10);
        let later = now + Duration::from_millis(100);
        assert_eq!(
            merged_control_flow(
                ControlFlow::WaitUntil(soon),
                ControlFlow::WaitUntil(later),
                now
            ),
            None
        );
        assert_eq!(
            merged_control_flow(
                ControlFlow::WaitUntil(soon),
                ControlFlow::Wait,
                now
            ),
            None
        );
        assert_eq!(
            merged_control_flow(
                ControlFlow::WaitUntil(later),
                ControlFlow::WaitUntil(soon),
                now
            ),
            Some(ControlFlow::WaitUntil(soon))
        );
        let elapsed = now - Duration::from_millis(5);
        assert_eq!(
            merged_control_flow(
                ControlFlow::WaitUntil(elapsed),
                ControlFlow::Wait,
                now
            ),
            Some(ControlFlow::Wait)
        );
    }
}

#[cfg(feature = "program")]
pub use program::Program;

pub use platform_specific::*;
