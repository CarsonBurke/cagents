//! Wayland side: an xdg toplevel parent with a desynchronized child
//! subsurface, set up the way `crates/cagents-ui/src/browser/fallback.rs`
//! does (empty input region, unit buffer scale, viewport destination), plus
//! linux-dmabuf v4 feedback and presentation-time feedback.

use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source,
    wl_keyboard, wl_region, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
};
use wayland_client::{delegate_noop, event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::text_input::zv3::client::{zwp_text_input_manager_v3, zwp_text_input_v3};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols::wp::presentation_time::client::{wp_presentation, wp_presentation_feedback};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;

#[derive(Default, Debug, Clone)]
pub struct Tranche {
    pub device: Option<u64>,
    pub flags: u32,
    pub formats: Vec<(u32, u64)>,
}

#[derive(Default, Debug)]
pub struct Feedback {
    table: Vec<(u32, u64)>,
    pub main_device: Option<u64>,
    pub tranches: Vec<Tranche>,
    current: Tranche,
    pub done: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Presented {
    pub seq: u64,
    pub commit_ns: u64,
    pub present_ns: u64,
    pub refresh_ns: u32,
    pub flags: u32,
    pub discarded: bool,
}

/// State shared with the CEF paint thread.
#[derive(Default)]
pub struct Shared {
    pub busy: Vec<bool>,
    pub presented: Vec<Presented>,
    pub releases: u64,
    pub clock_id: u32,
    // Input (spike item 2).
    pub keyboard_serial: Option<u32>,
    pub keyboard_focus: bool,
    pub selection: Option<(wl_data_offer::WlDataOffer, Vec<String>)>,
    pub selection_events: u32,
    pub text_input_entered: bool,
    pub configured_size: Option<(i32, i32)>,
    pub globals: Vec<String>,
}

/// One text-input-v3 `done`: the state to apply, per the protocol's order
/// (delete surrounding, insert commit, then show preedit).
#[derive(Debug, Clone, Default)]
pub struct TextInputDone {
    pub preedit: Option<(String, i32, i32)>,
    pub commit: Option<String>,
    pub delete: Option<(u32, u32)>,
    pub serial: u32,
}

pub type OfferMimes = Arc<Mutex<Vec<String>>>;

pub struct FeedbackData {
    pub seq: u64,
    pub commit_ns: u64,
}

pub struct State {
    pub compositor: Option<wl_compositor::WlCompositor>,
    pub subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    pub shm: Option<wl_shm::WlShm>,
    pub wm_base: Option<xdg_wm_base::XdgWmBase>,
    pub viewporter: Option<wp_viewporter::WpViewporter>,
    pub dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    pub presentation: Option<wp_presentation::WpPresentation>,
    pub feedback: Feedback,
    pub configured: Option<(i32, i32)>,
    pub shared: Arc<Mutex<Shared>>,
    pub closed: bool,
    pub seat: Option<wl_seat::WlSeat>,
    pub data_device_manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    pub text_input_manager: Option<zwp_text_input_manager_v3::ZwpTextInputManagerV3>,
    pending_text: TextInputDone,
    pub on_text_input: Option<fn(TextInputDone)>,
}

pub fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            state.shared.lock().unwrap().globals.push(format!("{interface}@{version}"));
            match interface.as_str() {
                "wl_seat" => state.seat = Some(registry.bind(name, version.min(7), qh, ())),
                "wl_data_device_manager" => state.data_device_manager = Some(registry.bind(name, version.min(3), qh, ())),
                "zwp_text_input_manager_v3" => state.text_input_manager = Some(registry.bind(name, 1, qh, ())),
                "wl_compositor" => state.compositor = Some(registry.bind(name, version.min(5), qh, ())),
                "wl_subcompositor" => state.subcompositor = Some(registry.bind(name, 1, qh, ())),
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => state.wm_base = Some(registry.bind(name, 1, qh, ())),
                "wp_viewporter" => state.viewporter = Some(registry.bind(name, 1, qh, ())),
                "zwp_linux_dmabuf_v1" if version >= 4 => state.dmabuf = Some(registry.bind(name, 4, qh, ())),
                "wp_presentation" => state.presentation = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_linux_dmabuf_feedback_v1::Event;
        let fb = &mut state.feedback;
        let dev = |bytes: &[u8]| -> Option<u64> { bytes.get(..8).map(|b| u64::from_ne_bytes(b.try_into().unwrap())) };
        match event {
            Event::FormatTable { fd, size } => unsafe {
                let ptr = libc::mmap(
                    std::ptr::null_mut(),
                    size as usize,
                    libc::PROT_READ,
                    libc::MAP_PRIVATE,
                    fd.as_raw_fd(),
                    0,
                );
                if ptr != libc::MAP_FAILED {
                    let bytes = std::slice::from_raw_parts(ptr as *const u8, size as usize);
                    fb.table = bytes
                        .chunks_exact(16)
                        .map(|c| {
                            (
                                u32::from_ne_bytes(c[0..4].try_into().unwrap()),
                                u64::from_ne_bytes(c[8..16].try_into().unwrap()),
                            )
                        })
                        .collect();
                    libc::munmap(ptr, size as usize);
                }
            },
            Event::MainDevice { device } => fb.main_device = dev(&device),
            Event::TrancheTargetDevice { device } => fb.current.device = dev(&device),
            Event::TrancheFlags { flags } => {
                fb.current.flags = match flags {
                    WEnum::Value(f) => f.bits(),
                    WEnum::Unknown(u) => u,
                }
            }
            Event::TrancheFormats { indices } => {
                for chunk in indices.chunks_exact(2) {
                    let index = u16::from_ne_bytes([chunk[0], chunk[1]]) as usize;
                    if let Some(entry) = fb.table.get(index) {
                        fb.current.formats.push(*entry);
                    }
                }
            }
            Event::TrancheDone => fb.tranches.push(std::mem::take(&mut fb.current)),
            Event::Done => fb.done = true,
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(s: &mut Self, base: &xdg_wm_base::XdgWmBase, e: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let _ = s;
        if let xdg_wm_base::Event::Ping { serial } = e {
            base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(s: &mut Self, surface: &xdg_surface::XdgSurface, e: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = e {
            surface.ack_configure(serial);
            if s.configured.is_none() {
                s.configured = Some((0, 0));
            }
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn event(s: &mut Self, _: &xdg_toplevel::XdgToplevel, e: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                s.configured = Some((width, height));
                s.shared.lock().unwrap().configured_size = Some((width, height));
            }
            xdg_toplevel::Event::Close => s.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for State {
    fn event(s: &mut Self, _: &wl_buffer::WlBuffer, e: wl_buffer::Event, index: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = e {
            let mut shared = s.shared.lock().unwrap();
            if let Some(b) = shared.busy.get_mut(*index) {
                *b = false;
            }
            shared.releases += 1;
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(_: &mut Self, _: &wl_buffer::WlBuffer, _: wl_buffer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wp_presentation::WpPresentation, ()> for State {
    fn event(s: &mut Self, _: &wp_presentation::WpPresentation, e: wp_presentation::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wp_presentation::Event::ClockId { clk_id } = e {
            s.shared.lock().unwrap().clock_id = clk_id;
        }
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, FeedbackData> for State {
    fn event(
        s: &mut Self,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        e: wp_presentation_feedback::Event,
        data: &FeedbackData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let record = match e {
            wp_presentation_feedback::Event::Presented { tv_sec_hi, tv_sec_lo, tv_nsec, refresh, flags, .. } => {
                let secs = ((tv_sec_hi as u64) << 32) | tv_sec_lo as u64;
                Some(Presented {
                    seq: data.seq,
                    commit_ns: data.commit_ns,
                    present_ns: secs * 1_000_000_000 + tv_nsec as u64,
                    refresh_ns: refresh,
                    flags: match flags {
                        WEnum::Value(f) => f.bits(),
                        WEnum::Unknown(u) => u,
                    },
                    discarded: false,
                })
            }
            wp_presentation_feedback::Event::Discarded => Some(Presented {
                seq: data.seq,
                commit_ns: data.commit_ns,
                present_ns: 0,
                refresh_ns: 0,
                flags: 0,
                discarded: true,
            }),
            _ => None,
        };
        if let Some(record) = record {
            s.shared.lock().unwrap().presented.push(record);
        }
    }
}

impl Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        e: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_linux_buffer_params_v1::Event::Failed = e {
            eprintln!("[spike] zwp_linux_buffer_params_v1.failed");
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(_: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(_: &mut Self, _: &wl_seat::WlSeat, _: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(s: &mut Self, _: &wl_keyboard::WlKeyboard, e: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let mut shared = s.shared.lock().unwrap();
        match e {
            wl_keyboard::Event::Enter { serial, .. } => {
                shared.keyboard_serial = Some(serial);
                shared.keyboard_focus = true;
                crate::input::host_log(format!("wl_keyboard.enter serial={serial}"));
            }
            wl_keyboard::Event::Leave { serial, .. } => {
                shared.keyboard_focus = false;
                crate::input::host_log(format!("wl_keyboard.leave serial={serial}"));
            }
            wl_keyboard::Event::Key { serial, key, state, .. } => {
                shared.keyboard_serial = Some(serial);
                crate::input::host_log(format!("wl_keyboard.key {key} {state:?}"));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for State {
    fn event(_: &mut Self, _: &wl_data_device_manager::WlDataDeviceManager, _: wl_data_device_manager::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for State {
    fn event(s: &mut Self, _: &wl_data_device::WlDataDevice, e: wl_data_device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_data_device::Event::Selection { id } => {
                let mut shared = s.shared.lock().unwrap();
                shared.selection_events += 1;
                let mimes = id
                    .as_ref()
                    .and_then(|o| o.data::<OfferMimes>().map(|m| m.lock().unwrap().clone()))
                    .unwrap_or_default();
                crate::input::host_log(format!("wl_data_device.selection offer={} mimes={mimes:?}", id.is_some()));
                shared.selection = id.map(|o| (o, mimes));
            }
            wl_data_device::Event::Enter { x, y, id, .. } => {
                crate::input::host_log(format!("wl_data_device.enter {x},{y} offer={}", id.is_some()))
            }
            wl_data_device::Event::Drop => crate::input::host_log("wl_data_device.drop".into()),
            wl_data_device::Event::Leave => crate::input::host_log("wl_data_device.leave".into()),
            _ => {}
        }
    }

    event_created_child!(State, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, OfferMimes::default()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, OfferMimes> for State {
    fn event(_: &mut Self, _: &wl_data_offer::WlDataOffer, e: wl_data_offer::Event, mimes: &OfferMimes, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_data_offer::Event::Offer { mime_type } = e {
            mimes.lock().unwrap().push(mime_type);
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, Arc<String>> for State {
    fn event(_: &mut Self, source: &wl_data_source::WlDataSource, e: wl_data_source::Event, text: &Arc<String>, _: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_data_source::Event::Send { mime_type, fd } => {
                let mut file = std::fs::File::from(fd);
                let _ = std::io::Write::write_all(&mut file, text.as_bytes());
                crate::input::host_log(format!("wl_data_source.send {mime_type} ({} bytes)", text.len()));
            }
            wl_data_source::Event::Cancelled => {
                crate::input::host_log("wl_data_source.cancelled".into());
                source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_text_input_manager_v3::ZwpTextInputManagerV3, ()> for State {
    fn event(_: &mut Self, _: &zwp_text_input_manager_v3::ZwpTextInputManagerV3, _: zwp_text_input_manager_v3::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, ()> for State {
    fn event(s: &mut Self, _: &zwp_text_input_v3::ZwpTextInputV3, e: zwp_text_input_v3::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use zwp_text_input_v3::Event;
        match e {
            Event::Enter { .. } => {
                s.shared.lock().unwrap().text_input_entered = true;
                crate::input::host_log("text_input_v3.enter".into());
            }
            Event::Leave { .. } => {
                s.shared.lock().unwrap().text_input_entered = false;
                crate::input::host_log("text_input_v3.leave".into());
            }
            Event::PreeditString { text, cursor_begin, cursor_end } => {
                s.pending_text.preedit = text.map(|t| (t, cursor_begin, cursor_end))
            }
            Event::CommitString { text } => s.pending_text.commit = text,
            Event::DeleteSurroundingText { before_length, after_length } => {
                s.pending_text.delete = Some((before_length, after_length))
            }
            Event::Done { serial } => {
                let mut done = std::mem::take(&mut s.pending_text);
                done.serial = serial;
                crate::input::host_log(format!("text_input_v3.done {done:?}"));
                if let Some(f) = s.on_text_input {
                    f(done);
                }
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_subsurface::WlSubsurface);
delegate_noop!(State: ignore wl_region::WlRegion);
delegate_noop!(State: ignore wp_viewporter::WpViewporter);
delegate_noop!(State: ignore wp_viewport::WpViewport);
delegate_noop!(State: ignore zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1);

pub struct Window {
    pub conn: Connection,
    pub queue: EventQueue<State>,
    pub state: State,
    pub qh: QueueHandle<State>,
    pub parent: wl_surface::WlSurface,
    pub child: wl_surface::WlSurface,
    _subsurface: wl_subsurface::WlSubsurface,
    _viewport: wp_viewport::WpViewport,
    _toplevel: xdg_toplevel::XdgToplevel,
    _xdg: xdg_surface::XdgSurface,
    pub keyboard: Option<wl_keyboard::WlKeyboard>,
    pub data_device: Option<wl_data_device::WlDataDevice>,
    pub text_input: Option<zwp_text_input_v3::ZwpTextInputV3>,
}

impl Window {
    /// `width`x`height` is the logical (surface) size; the child's buffers
    /// may be larger (fractional scale) and are viewported down to it.
    pub fn connect(width: u32, height: u32) -> Result<Self, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("wayland connect: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = State {
            compositor: None,
            subcompositor: None,
            shm: None,
            wm_base: None,
            viewporter: None,
            dmabuf: None,
            presentation: None,
            feedback: Feedback::default(),
            configured: None,
            shared: Arc::new(Mutex::new(Shared::default())),
            closed: false,
            seat: None,
            data_device_manager: None,
            text_input_manager: None,
            pending_text: TextInputDone::default(),
            on_text_input: None,
        };
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        let dmabuf = state.dmabuf.clone().ok_or("compositor lacks zwp_linux_dmabuf_v1 v4")?;
        dmabuf.get_default_feedback(&qh, ());
        while !state.feedback.done {
            queue.blocking_dispatch(&mut state).map_err(|e| e.to_string())?;
        }
        let compositor = state.compositor.clone().ok_or("no wl_compositor")?;
        let subcompositor = state.subcompositor.clone().ok_or("no wl_subcompositor")?;
        let viewporter = state.viewporter.clone().ok_or("no wp_viewporter")?;
        let wm_base = state.wm_base.clone().ok_or("no xdg_wm_base")?;
        let parent = compositor.create_surface(&qh, ());
        let xdg = wm_base.get_xdg_surface(&parent, &qh, ());
        let toplevel = xdg.get_toplevel(&qh, ());
        toplevel.set_title("cef-frame-path spike".into());
        toplevel.set_app_id("cef-frame-path".into());
        toplevel.set_fullscreen(None);
        parent.commit();
        while state.configured.is_none() {
            queue.blocking_dispatch(&mut state).map_err(|e| e.to_string())?;
        }
        // Parent content: an opaque shm buffer, as libcosmic's window would be.
        let shm = state.shm.clone().ok_or("no wl_shm")?;
        let size = (width * height * 4) as usize;
        let fd = unsafe {
            let fd = libc::memfd_create(c"spike-parent".as_ptr(), libc::MFD_CLOEXEC);
            libc::ftruncate(fd, size as i64);
            let ptr = libc::mmap(std::ptr::null_mut(), size, libc::PROT_WRITE, libc::MAP_SHARED, fd, 0) as *mut u32;
            std::slice::from_raw_parts_mut(ptr, size / 4).fill(0xff20_2020);
            libc::munmap(ptr.cast(), size);
            OwnedFd::from_raw_fd(fd)
        };
        let pool = shm.create_pool(fd.as_fd(), size as i32, &qh, ());
        let parent_buffer =
            pool.create_buffer(0, width as i32, height as i32, (width * 4) as i32, wl_shm::Format::Xrgb8888, &qh, ());
        parent.attach(Some(&parent_buffer), 0, 0);
        parent.damage_buffer(0, 0, width as i32, height as i32);
        parent.commit();

        let child = compositor.create_surface(&qh, ());
        let subsurface = subcompositor.get_subsurface(&child, &parent, &qh, ());
        let viewport = viewporter.get_viewport(&child, &qh, ());
        let region = compositor.create_region(&qh, ());
        child.set_input_region(Some(&region));
        region.destroy();
        subsurface.set_desync();
        subsurface.set_position(0, 0);
        child.set_buffer_scale(1);
        viewport.set_destination(width as i32, height as i32);
        child.commit();
        parent.commit();
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        let keyboard = state.seat.as_ref().map(|seat| seat.get_keyboard(&qh, ()));
        let data_device = match (&state.data_device_manager, &state.seat) {
            (Some(m), Some(seat)) => Some(m.get_data_device(seat, &qh, ())),
            _ => None,
        };
        let text_input = match (&state.text_input_manager, &state.seat) {
            (Some(m), Some(seat)) => Some(m.get_text_input(seat, &qh, ())),
            _ => None,
        };
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        let _ = Instant::now();
        Ok(Self {
            conn,
            queue,
            state,
            qh,
            parent,
            child,
            _subsurface: subsurface,
            _viewport: viewport,
            _toplevel: toplevel,
            _xdg: xdg,
            keyboard,
            data_device,
            text_input,
        })
    }

    pub fn create_buffer(&mut self, index: usize, width: u32, height: u32, modifier: u64, planes: &[crate::vk::Plane]) -> wl_buffer::WlBuffer {
        let params = self.state.dmabuf.as_ref().unwrap().create_params(&self.qh, ());
        for (i, plane) in planes.iter().enumerate() {
            params.add(plane.fd.as_fd(), i as u32, plane.offset, plane.stride, (modifier >> 32) as u32, modifier as u32);
        }
        let buffer = params.create_immed(width as i32, height as i32, DRM_FORMAT_ARGB8888, zwp_linux_buffer_params_v1::Flags::empty(), &self.qh, index);
        params.destroy();
        buffer
    }
}

pub fn dev_major_minor(dev: u64) -> (u32, u32) {
    (libc::major(dev), libc::minor(dev))
}

pub fn render_node_for(dev: u64) -> Option<String> {
    let (maj, min) = dev_major_minor(dev);
    let dir = format!("/sys/dev/char/{maj}:{min}/device/drm");
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let name = e.file_name().into_string().ok()?;
        name.starts_with("renderD").then(|| format!("/dev/dri/{name}"))
    })
}

pub fn dev_of_path(path: &str) -> Option<u64> {
    let c = std::ffi::CString::new(path).ok()?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::stat(c.as_ptr(), &mut st) } == 0).then_some(st.st_rdev)
}

pub fn _proxy_alive<P: Proxy>(p: &P) -> bool {
    p.is_alive()
}
