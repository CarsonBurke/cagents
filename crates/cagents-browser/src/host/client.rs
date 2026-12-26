//! CEF's handler objects: the application, and one client per pane.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use cagents_browser::{
    agent,
    keyring::PasswordStore,
    protocol::{self as wire, Event, PaneId, Request},
};
use cef::*;

use crate::{host, render};

/// Switches for every Chromium process.
const SWITCHES: &[(&str, Option<&str>)] = &[
    ("ozone-platform", Some("wayland")),
    // CEF's windowless views take their scale from the host's screen info.
    // Chromium's own fractional-scale support would also apply the
    // compositor's scale and paint at the wrong size.
    ("disable-features", Some("WaylandFractionalScaleV1")),
    // Shared-texture frames come from the GPU process as DMA-BUFs only
    // through ANGLE's Vulkan backend.
    (
        "enable-features",
        Some("Vulkan,DefaultANGLEVulkan,VulkanFromANGLE"),
    ),
    // Chromium's own sign-in window has nowhere to open: the host is asked.
    ("disable-chrome-login-prompt", None),
];

/// The store the person's profile keeps its cookie key in, which the pane
/// host chooses before CEF starts. Chromium's own choice could open a
/// keyring password dialog that holds every cookie until it is answered.
static PASSWORD_STORE: OnceLock<PasswordStore> = OnceLock::new();

/// Names the password store for the browser process's command line.
pub fn set_password_store(store: PasswordStore) {
    let _ = PASSWORD_STORE.set(store);
}

#[derive(Clone)]
struct Application;

wrap_app! {
    struct AppBuilder {
        application: Application,
    }

    impl App {
        fn on_before_command_line_processing(
            &self,
            process_type: Option<&CefStringUtf16>,
            command_line: Option<&mut CommandLine>,
        ) {
            let Some(command_line) = command_line else { return };
            // Only the browser process, whose type is empty, serves DevTools.
            let browser = process_type.is_none_or(|kind| kind.to_string().is_empty());
            // A snapshot host never serves DevTools: its pages are no
            // agent's to drive.
            if browser && !crate::snapshot::role() && crate::devtools::take_pipe() {
                command_line.append_switch(Some(&CefString::from(crate::devtools::SWITCH)));
            }
            let switches = if crate::snapshot::role() { crate::snapshot::SWITCHES } else { SWITCHES };
            // Tests run the pane host with no compositor and no GPU: pages
            // load and run, and nothing is painted.
            let headless = std::env::var_os(wire::HEADLESS_ENV).is_some();
            for (name, value) in switches {
                let value = match (*name, value) {
                    ("ozone-platform", _) if headless => &Some("headless"),
                    _ => value,
                };
                let name = CefString::from(*name);
                match value {
                    Some(value) => command_line.append_switch_with_value(Some(&name), Some(&CefString::from(*value))),
                    None => command_line.append_switch(Some(&name)),
                }
            }
            if headless {
                command_line.append_switch(Some(&CefString::from("disable-gpu")));
            }
            if !crate::snapshot::role() {
                let store = PASSWORD_STORE.get().copied().unwrap_or(PasswordStore::Basic);
                command_line.append_switch_with_value(
                    Some(&CefString::from("password-store")),
                    Some(&CefString::from(store.switch())),
                );
            }
        }

        // The snapshot host's pages have no clipboard to bridge.
        fn render_process_handler(&self) -> Option<RenderProcessHandler> {
            (!crate::snapshot::role()).then(render::handler)
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(BrowserProcessBuilder::new(Application))
        }

        fn on_register_custom_schemes(&self, registrar: Option<&mut SchemeRegistrar>) {
            if let Some(registrar) = registrar
                && crate::snapshot::role()
            {
                crate::snapshot::register_scheme(registrar);
            }
        }
    }
}

wrap_browser_process_handler! {
    struct BrowserProcessBuilder {
        application: Application,
    }

    impl BrowserProcessHandler {
        /// Another host was started with this one's profile, as another
        /// cagents window's is, and exits. Unhandled, Chromium would open a
        /// window of its own for it.
        fn on_already_running_app_relaunch(
            &self,
            _command_line: Option<&mut CommandLine>,
            _current_directory: Option<&CefString>,
        ) -> i32 {
            1
        }
    }
}

pub fn app() -> App {
    AppBuilder::new(Application)
}

#[derive(Clone)]
struct HostTask {
    request: Option<Request>,
    quit: bool,
    /// Releases a pane's keys held for a paste, at the hold's generation.
    release: Option<(PaneId, u64)>,
    /// Lets an agent profile's context go, at the release's generation.
    forget: Option<(agent::Profile, u64)>,
    /// Checks that a pane's GPU frames arrived, unless a later check waits.
    frames: Option<(PaneId, u64)>,
    /// Ends the check of GPU frames, if it is still waiting.
    check: bool,
    /// Retries opening a fresh Vulkan blitter after `VK_ERROR_DEVICE_LOST`.
    reopen_blitter: bool,
    /// Goes on with a pane's drop of files: see [`host::go_on_dropping`].
    dropping: Option<PaneId>,
    /// Closes a browser from the loop rather than within its own callbacks.
    close: Option<Browser>,
}

wrap_task! {
    struct TaskBuilder {
        task: HostTask,
    }

    impl Task {
        fn execute(&self) {
            if self.task.quit {
                quit_message_loop();
            } else if let Some((pane, generation)) = self.task.release {
                host::release_held(pane, Some(generation));
            } else if let Some((profile, generation)) = &self.task.forget {
                host::forget_profile(profile, *generation);
            } else if let Some((pane, check)) = self.task.frames {
                host::check_frames(pane, check);
            } else if self.task.check {
                host::check_overdue();
            } else if self.task.reopen_blitter {
                host::try_reopen_blitter();
            } else if let Some(pane) = self.task.dropping {
                host::go_on_dropping(pane);
            } else if let Some(browser) = &self.task.close {
                if let Some(browser) = browser.host() {
                    browser.close_browser(1);
                }
            } else {
                host::handle(self.task.request.clone());
            }
        }
    }
}

/// A request for the message loop, or `None` for the UI closing its end.
pub fn task(request: Option<Request>) -> Task {
    TaskBuilder::new(HostTask {
        request,
        quit: false,
        release: None,
        forget: None,
        frames: None,
        check: false,
        reopen_blitter: false,
        dropping: None,
        close: None,
    })
}

/// Closes `browser`, by force: see `host::close_browser`.
pub fn close_task(browser: Browser) -> Task {
    TaskBuilder::new(HostTask {
        request: None,
        quit: false,
        release: None,
        forget: None,
        frames: None,
        check: false,
        reopen_blitter: false,
        dropping: None,
        close: Some(browser),
    })
}

/// Releases a pane's keys held for a paste, unless the hold was extended.
pub fn release_task(pane: PaneId, generation: u64) -> Task {
    TaskBuilder::new(HostTask {
        request: None,
        quit: false,
        release: Some((pane, generation)),
        forget: None,
        frames: None,
        check: false,
        reopen_blitter: false,
        dropping: None,
        close: None,
    })
}

/// Goes on with pane `pane`'s drop of files: see [`host::go_on_dropping`].
pub fn drop_task(pane: PaneId) -> Task {
    TaskBuilder::new(HostTask {
        request: None,
        quit: false,
        release: None,
        forget: None,
        frames: None,
        check: false,
        reopen_blitter: false,
        dropping: Some(pane),
        close: None,
    })
}

/// Lets agent profile `profile`'s context go, unless a pane opened in it
/// since the release at `generation`.
pub fn forget_task(profile: agent::Profile, generation: u64) -> Task {
    TaskBuilder::new(HostTask {
        request: None,
        quit: false,
        release: None,
        forget: Some((profile, generation)),
        frames: None,
        check: false,
        reopen_blitter: false,
        dropping: None,
        close: None,
    })
}

/// Checks that pane `pane`'s GPU frames arrived: see [`host::check_frames`].
pub fn frames_task(pane: PaneId, check: u64) -> Task {
    TaskBuilder::new(HostTask {
        request: None,
        quit: false,
        release: None,
        forget: None,
        frames: Some((pane, check)),
        check: false,
        reopen_blitter: false,
        dropping: None,
        close: None,
    })
}

/// Ends the check of GPU frames, if it is still waiting: see
/// [`host::check_overdue`].
pub fn check_task() -> Task {
    TaskBuilder::new(HostTask {
        request: None,
        quit: false,
        release: None,
        forget: None,
        frames: None,
        check: true,
        reopen_blitter: false,
        dropping: None,
        close: None,
    })
}

/// Retries opening a fresh Vulkan blitter after GPU loss: see
/// [`host::try_reopen_blitter`].
pub fn reopen_blitter_task() -> Task {
    TaskBuilder::new(HostTask {
        request: None,
        quit: false,
        release: None,
        forget: None,
        frames: None,
        check: false,
        reopen_blitter: true,
        dropping: None,
        close: None,
    })
}

/// Stops the message loop, closed browsers or not.
pub fn quit_task() -> Task {
    TaskBuilder::new(HostTask {
        request: None,
        quit: true,
        release: None,
        forget: None,
        frames: None,
        check: false,
        reopen_blitter: false,
        dropping: None,
        close: None,
    })
}

/// Which pane a handler serves, and whether it runs in an agent's profile.
#[derive(Clone, Copy)]
struct Pane(PaneId, bool);

/// Chromium's user agent, as it reduces it for every page: only its major
/// version varies.
fn user_agent() -> String {
    format!(
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{}.0.0.0 Safari/537.36",
        cef_dll_sys::CHROME_VERSION_MAJOR
    )
}

fn text(value: Option<&CefString>) -> Option<String> {
    value.map(ToString::to_string)
}

wrap_render_handler! {
    struct RenderBuilder {
        pane: Pane,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                let (width, height, _) = host::view_size(self.pane.0);
                *rect = Rect { x: 0, y: 0, width, height };
            }
        }

        fn on_text_selection_changed(
            &self,
            _browser: Option<&mut Browser>,
            selected_text: Option<&CefString>,
            _selected_range: Option<&Range>,
        ) {
            host::selection_changed(self.pane.0, text(selected_text).filter(|text| !text.is_empty()));
        }

        fn screen_info(&self, _browser: Option<&mut Browser>, screen_info: Option<&mut ScreenInfo>) -> ::std::os::raw::c_int {
            let Some(screen_info) = screen_info else { return 0 };
            let (width, height, scale) = host::view_size(self.pane.0);
            screen_info.device_scale_factor = scale;
            screen_info.rect = Rect { x: 0, y: 0, width, height };
            screen_info.available_rect = screen_info.rect.clone();
            1
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
                return;
            };
            let len = (width as usize).checked_mul(height as usize).and_then(|pixels| pixels.checked_mul(4));
            let Some(len) = len.filter(|len| *len > 0 && !buffer.is_null()) else {
                return;
            };
            // SAFETY: CEF passes a BGRA frame of `width` by `height` pixels,
            // rows packed, valid for the length of the callback.
            let bytes = unsafe { std::slice::from_raw_parts(buffer, len) };
            let frame = cagents_browser::frames::Pixels {
                bytes,
                stride: width as usize * 4,
                size: wire::Size::new(width, height),
            };
            host::painted_in_memory(self.pane.0, type_ == PaintElementType::POPUP, dirty_rects.unwrap_or(&[]), &frame);
        }

        fn on_accelerated_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            dirty_rects: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            if let Some(info) = info {
                host::painted(self.pane.0, type_ == PaintElementType::POPUP, dirty_rects.unwrap_or(&[]), info);
            }
        }

        fn on_popup_show(&self, _browser: Option<&mut Browser>, show: ::std::os::raw::c_int) {
            host::popup_shown(self.pane.0, show == 1);
        }

        fn on_popup_size(&self, _browser: Option<&mut Browser>, rect: Option<&Rect>) {
            if let Some(rect) = rect {
                host::popup_rect(self.pane.0, rect);
            }
        }

        fn on_ime_composition_range_changed(
            &self,
            _browser: Option<&mut Browser>,
            _selected_range: Option<&Range>,
            character_bounds: Option<&[Rect]>,
        ) {
            host::composition_bounds(self.pane.0, character_bounds.unwrap_or(&[]));
        }

        // A drag carries Chromium's own drag data, which never passes the
        // system clipboard. The host plays it back into this pane alone, and
        // only one the person's press began: see `cagents_browser::drag`.
        fn start_dragging(
            &self,
            _browser: Option<&mut Browser>,
            drag_data: Option<&mut DragData>,
            allowed_ops: DragOperationsMask,
            x: ::std::os::raw::c_int,
            y: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            drag_data.is_some_and(|data| host::start_drag(self.pane.0, data, allowed_ops, x, y)).into()
        }

        fn update_drag_cursor(&self, _browser: Option<&mut Browser>, operation: DragOperationsMask) {
            host::drag_operation(self.pane.0, operation);
        }
    }
}

/// The CSS cursor a CEF cursor type is.
fn cursor(cursor: CursorType) -> wire::Cursor {
    use wire::Cursor;
    match cursor {
        CursorType::HAND => Cursor::Pointer,
        CursorType::IBEAM => Cursor::Text,
        CursorType::VERTICALTEXT => Cursor::VerticalText,
        CursorType::WAIT => Cursor::Wait,
        CursorType::PROGRESS => Cursor::Progress,
        CursorType::HELP => Cursor::Help,
        CursorType::CROSS => Cursor::Crosshair,
        CursorType::CELL => Cursor::Cell,
        CursorType::CONTEXTMENU => Cursor::ContextMenu,
        CursorType::ALIAS => Cursor::Alias,
        CursorType::COPY => Cursor::Copy,
        CursorType::MOVE => Cursor::Move,
        CursorType::NODROP => Cursor::NoDrop,
        CursorType::NOTALLOWED => Cursor::NotAllowed,
        CursorType::GRAB => Cursor::Grab,
        CursorType::GRABBING => Cursor::Grabbing,
        CursorType::NONE => Cursor::None,
        CursorType::ZOOMIN => Cursor::ZoomIn,
        CursorType::ZOOMOUT => Cursor::ZoomOut,
        CursorType::COLUMNRESIZE => Cursor::ColResize,
        CursorType::ROWRESIZE => Cursor::RowResize,
        CursorType::EASTRESIZE | CursorType::WESTRESIZE | CursorType::EASTWESTRESIZE => {
            Cursor::EwResize
        }
        CursorType::NORTHRESIZE | CursorType::SOUTHRESIZE | CursorType::NORTHSOUTHRESIZE => {
            Cursor::NsResize
        }
        CursorType::NORTHEASTRESIZE
        | CursorType::SOUTHWESTRESIZE
        | CursorType::NORTHEASTSOUTHWESTRESIZE => Cursor::NeswResize,
        CursorType::NORTHWESTRESIZE
        | CursorType::SOUTHEASTRESIZE
        | CursorType::NORTHWESTSOUTHEASTRESIZE => Cursor::NwseResize,
        CursorType::MIDDLEPANNING
        | CursorType::MIDDLE_PANNING_VERTICAL
        | CursorType::MIDDLE_PANNING_HORIZONTAL
        | CursorType::EASTPANNING
        | CursorType::NORTHPANNING
        | CursorType::NORTHEASTPANNING
        | CursorType::NORTHWESTPANNING
        | CursorType::SOUTHPANNING
        | CursorType::SOUTHEASTPANNING
        | CursorType::SOUTHWESTPANNING
        | CursorType::WESTPANNING => Cursor::AllScroll,
        _ => Cursor::Default,
    }
}

/// Asks for the pane an agent's page wants opened, or refuses it. The daemon
/// decides where an agent's new window opens.
fn agent_popup(
    pane: wire::PaneId,
    url: Option<String>,
    background: bool,
    opener: Option<&str>,
    gesture: bool,
) {
    if url
        .as_deref()
        .is_none_or(|url| agent::popup_allowed(url, opener))
    {
        let popup = Event::Popup {
            pane,
            url,
            background,
            opened: None,
        };
        host::send(popup, Vec::new());
        return;
    }
    eprintln!("cagents-browser: refused a popup from an agent's page");
    if gesture {
        let scheme = wire::scheme(url.as_deref().unwrap_or_default());
        let refused = Event::Refused {
            pane,
            scheme,
            popup: true,
        };
        host::send(refused, Vec::new());
    }
}

wrap_life_span_handler! {
    struct LifeSpanBuilder {
        pane: Pane,
    }

    impl LifeSpanHandler {
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            popup_id: ::std::os::raw::c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
            popup_features: Option<&PopupFeatures>,
            window_info: Option<&mut WindowInfo>,
            client: Option<&mut Option<Client>>,
            settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if host::is_retiring(self.pane.0) {
                return 1;
            }
            let url = text(target_url).filter(|url| !url.is_empty());
            // The person's page has its window, in a pane the UI then shows.
            if !self.pane.1 {
                // A page opens one by the person's press or key, which counts
                // for a few seconds, and never by itself: a pane takes room in
                // the workspace and may take the keyboard. Chrome's own popup
                // blocker doesn't run for these browsers.
                if user_gesture == 0 {
                    return 1;
                }
                let (Some(window), Some(client), Some(settings)) = (window_info, client, settings)
                else {
                    return 1;
                };
                let is_window = popup_features.is_some_and(|features| features.is_popup != 0);
                let background = target_disposition == WindowOpenDisposition::NEW_BACKGROUND_TAB;
                let placed = (is_window, background);
                *client = host::popup_opening(self.pane.0, popup_id, url, placed, window, settings);
                return i32::from(client.is_none());
            }
            // An agent's page opens no window it couldn't navigate to. A
            // popup opens a whole page, of the opener's origin if a blob,
            // and a file only from a file.
            let opener = frame.map(|frame| CefString::from(&frame.url()).to_string());
            let background = target_disposition == WindowOpenDisposition::NEW_BACKGROUND_TAB;
            agent_popup(self.pane.0, url, background, opener.as_deref(), user_gesture != 0);
            1
        }

        fn on_before_popup_aborted(
            &self,
            _browser: Option<&mut Browser>,
            popup_id: ::std::os::raw::c_int,
        ) {
            host::popup_aborted(self.pane.0, popup_id);
        }

        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                host::created(self.pane.0, browser.clone());
            }
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            stop_saving(self.pane.0);
            crate::downloads::pane_closing(self.pane.0);
            crate::pdf_fetch::pane_closing(self.pane.0);
            host::closed(self.pane.0);
        }
    }
}

wrap_load_handler! {
    struct LoadBuilder {
        pane: Pane,
    }

    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            browser: Option<&mut Browser>,
            is_loading: ::std::os::raw::c_int,
            _can_go_back: ::std::os::raw::c_int,
            _can_go_forward: ::std::os::raw::c_int,
        ) {
            let pane = self.pane.0;
            host::send(Event::Loading { pane, loading: is_loading == 1 }, Vec::new());
            if is_loading == 0 {
                host::certificate_gone(pane);
                host::tell_cut_off();
                host::loaded(pane);
            }
            if let Some(browser) = browser.and_then(|browser| browser.host()) {
                send_history(pane, &browser);
            }
        }

        fn on_load_start(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            transition_type: TransitionType,
        ) {
            let Some(frame) = frame else { return };
            let main = frame.is_main() == 1;
            // A new document, or a new PDF in the viewer, has nothing
            // selected until it says so.
            if main || agent::pdf_viewer(&CefString::from(&frame.url()).to_string()) {
                host::selection_changed(self.pane.0, None);
            }
            host::forget_menu(
                self.pane.0,
                &CefString::from(&frame.identifier()).to_string(),
                main,
            );
            if main {
                host::committed(self.pane.0);
                if browser.as_deref().and_then(page_status) != Some(401) {
                    host::sign_in_taken(self.pane.0);
                }
                let arrival = arrival(transition_type);
                let unverified = !self.pane.1
                    && browser.as_deref().is_some_and(|browser| host::unverified(self.pane.0, browser));
                host::send(Event::Document { pane: self.pane.0, arrival, unverified }, Vec::new());
                host::restore_scroll(self.pane.0, frame);
                if let Some(browser) = browser.and_then(|browser| browser.host()) {
                    send_history(self.pane.0, &browser);
                }
            }
        }

        fn on_load_end(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            http_status_code: ::std::os::raw::c_int,
        ) {
            let (Some(browser), Some(frame)) = (browser, frame) else { return };
            if !self.pane.1 && frame.is_main() == 1 {
                let url = CefString::from(&frame.url()).to_string();
                host::answered(self.pane.0, browser, &url, http_status_code == 401);
            }
        }

        // Chromium's own page took the place of the one that failed, with no
        // start of a load to tell of it. A refusal without a page of its own
        // is one.
        fn on_load_error(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            error_code: Errorcode,
            _error_text: Option<&CefString>,
            failed_url: Option<&CefString>,
        ) {
            let (Some(browser), Some(frame)) = (browser, frame) else { return };
            if !self.pane.1 && frame.is_main() == 1 {
                let url = text(failed_url).unwrap_or_default();
                if error_code != Errorcode::ABORTED {
                    host::sign_in_question_gone(self.pane.0);
                }
                // Any refusal or fault without a page, so the page's own
                // status tells which.
                if error_code == Errorcode::HTTP_RESPONSE_CODE_FAILURE
                    && page_status(browser) == Some(401)
                {
                    host::answered(self.pane.0, browser, &url, true);
                }
                host::load_failed(self.pane.0, &url);
            }
        }
    }
}

/// The status the server gave the page `browser` shows.
fn page_status(browser: &Browser) -> Option<::std::os::raw::c_int> {
    let entry = browser.host()?.visible_navigation_entry()?;
    Some(entry.http_status_code())
}

/// How a main frame's new document came, from the navigation's transition.
/// Back and forward are neither a reload nor a typed address, though they
/// repeat one.
fn arrival(transition: TransitionType) -> wire::Arrival {
    let raw = transition.get_raw();
    if raw & TransitionType::FORWARD_BACK_FLAG.get_raw() != 0 {
        return wire::Arrival::History;
    }
    match raw & TransitionType::SOURCE_MASK.get_raw() {
        core if core == TransitionType::RELOAD.get_raw() => wire::Arrival::Reload,
        core if core == TransitionType::EXPLICIT.get_raw() => wire::Arrival::Typed,
        _ => wire::Arrival::Other,
    }
}

wrap_display_handler! {
    struct DisplayBuilder {
        pane: Pane,
    }

    impl DisplayHandler {
        fn on_address_change(&self, browser: Option<&mut Browser>, frame: Option<&mut Frame>, url: Option<&CefString>) {
            if frame.is_some_and(|frame| frame.is_main() == 1)
                && let Some(url) = text(url)
            {
                host::address_changed(self.pane.0, &url);
                host::send(Event::Address { pane: self.pane.0, url }, Vec::new());
                // A page's `history.pushState`, which changes no loading
                // state, has a new entry to report. Cross-document loads
                // report theirs in `on_load_start`, after `Event::Document`,
                // and again when loading finishes.
                if let Some(browser) = browser
                    && browser.is_loading() == 0
                    && let Some(host) = browser.host()
                {
                    send_history(self.pane.0, &host);
                }
            }
        }

        fn on_title_change(&self, browser: Option<&mut Browser>, title: Option<&CefString>) {
            // Chromium gives a page that has no title, or none yet, its
            // address for one. Only the page's history entry tells the two
            // apart: its title is the one the page wrote. The visible entry
            // could be one still loading.
            let written = Entries::default();
            if let Some(host) = browser.and_then(|browser| browser.host()) {
                let mut visitor = EntriesBuilder::new(written.clone());
                host.navigation_entries(Some(&mut visitor), 1);
            }
            let written = written.take().title;
            let title = text(title).filter(|title| !title.is_empty() && *title == written);
            host::send(Event::Title { pane: self.pane.0, title }, Vec::new());
        }

        fn on_cursor_change(
            &self,
            _browser: Option<&mut Browser>,
            _cursor: ::std::os::raw::c_ulong,
            type_: CursorType,
            _custom_cursor_info: Option<&CursorInfo>,
        ) -> ::std::os::raw::c_int {
            // A page's own cursor image shows as the arrow, for now.
            host::cursor_changed(self.pane.0, cursor(type_));
            1
        }
    }
}

/// The PDF the pane's main frame was last sent, when its last response was
/// one: written on CEF's IO thread as the response arrives, before the
/// document commits and Chromium opens its viewer in it.
type MainPdf = Arc<Mutex<Option<agent::PdfResponse>>>;

wrap_resource_request_handler! {
    struct MainResponseBuilder {
        pdf: MainPdf,
    }

    impl ResourceRequestHandler {
        // The binding's default cancels the request.
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut cef::Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            ReturnValue::CONTINUE
        }

        fn on_resource_response(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut cef::Request>,
            response: Option<&mut Response>,
        ) -> ::std::os::raw::c_int {
            let pdf = request.zip(response).and_then(|(request, response)| {
                let header = CefString::from(
                    &request.header_by_name(Some(&CefString::from("User-Agent"))),
                )
                .to_string();
                let ua = if header.trim().is_empty() {
                    user_agent()
                } else {
                    header
                };
                agent::PdfResponse::new(
                    &CefString::from(&request.url()).to_string(),
                    &CefString::from(&response.mime_type()).to_string(),
                    ua,
                )
            });
            *self.pdf.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = pdf;
            0
        }
    }
}

wrap_task! {
    struct ChallengedBuilder {
        pane: PaneId,
        url: String,
        callback: AuthCallback,
    }

    impl Task {
        fn execute(&self) {
            host::challenged(self.pane, &self.url, &self.callback);
        }
    }
}

wrap_resource_request_handler! {
    struct RefusedBuilder;

    // Refuses a request: see `host::overreaching`.
    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut cef::Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            ReturnValue::CANCEL
        }
    }
}

wrap_resource_request_handler! {
    struct WaitClearBuilder;

    // Holds a loopback navigation until Chromium finishes forgetting its
    // host-wide certificate exceptions: see `host::wait_for_clear`.
    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut cef::Request>,
            callback: Option<&mut Callback>,
        ) -> ReturnValue {
            match (request, callback) {
                (Some(request), Some(callback)) => {
                    let url = CefString::from(&request.url()).to_string();
                    host::wait_for_clear(url, callback)
                }
                _ => ReturnValue::CONTINUE,
            }
        }
    }
}

wrap_request_handler! {
    struct RequestBuilder {
        pane: Pane,
        pdf: MainPdf,
    }

    impl RequestHandler {
        // What would open in a tab of its own, before any page is asked
        // whether it may be left: a link pressed with the middle button, or
        // with Ctrl or Shift held. Left to itself it opens over the page.
        fn on_open_urlfrom_tab(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            target_url: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let page = browser
                .and_then(|browser| browser.main_frame())
                .map(|frame| CefString::from(&frame.url()).to_string())
                .unwrap_or_default();
            let url = target_url.map(CefString::to_string).unwrap_or_default();
            if !self.pane.1 && host::opened_by_drop(self.pane.0, &url, &page) {
                return 1;
            }
            let background = target_disposition == WindowOpenDisposition::NEW_BACKGROUND_TAB;
            let apart = background
                || target_disposition == WindowOpenDisposition::NEW_FOREGROUND_TAB
                || target_disposition == WindowOpenDisposition::NEW_WINDOW;
            // A page can press its own links, but not open panes by it.
            if !apart || user_gesture == 0 || url.is_empty() || host::is_retiring(self.pane.0) {
                return 0;
            }
            // A pane opens at an address as the person's own, and Chromium
            // keeps pages from going to these.
            if url.starts_with("data:") {
                return 1;
            }
            let (pane, url) = (self.pane.0, Some(url));
            if self.pane.1 {
                let opener = frame.map(|frame| CefString::from(&frame.url()).to_string());
                agent_popup(pane, url, background, opener.as_deref(), true);
            } else {
                let popup = Event::Popup { pane, url, background, opened: None };
                host::send(popup, Vec::new());
            }
            1
        }

        // Every navigation of every frame passes here before it starts: the
        // address bar's, a link's, a script's, and each redirect. An
        // agent's page goes nowhere but web pages and local files. The
        // person hears of a refusal only when a press or key of theirs led
        // to it; the host says so for the address bar's, which CEF counts
        // as no gesture. A page's own attempts, and redirects, are refused
        // unannounced, so a page can't repeat them at the person.
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut cef::Request>,
            user_gesture: ::std::os::raw::c_int,
            is_redirect: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            if host::is_retiring(self.pane.0) {
                let url = request
                    .map(|request| CefString::from(&request.url()).to_string())
                    .unwrap_or_default();
                return i32::from(url != "about:blank");
            }
            if !self.pane.1 {
                let main = frame.is_none_or(|frame| frame.is_main() == 1);
                if main {
                    host::certificate_gone(self.pane.0);
                }
                let url = request.map(|request| CefString::from(&request.url()).to_string());
                if main {
                    host::sign_in_goes(self.pane.0, url.as_deref());
                }
                return url.is_some_and(|url| !host::may_browse(&url, main)).into();
            }
            let main = frame.as_ref().is_none_or(|frame| frame.is_main() == 1);
            let parent = frame
                .as_ref()
                .and_then(|frame| frame.parent())
                .map(|parent| (CefString::from(&parent.url()).to_string(), parent.is_main() == 1));
            let current = frame.map(|frame| CefString::from(&frame.url()).to_string());
            let url = request.map(|request| CefString::from(&request.url()).to_string()).unwrap_or_default();
            if agent::navigation_allowed(&url, main, current.as_deref()) {
                return 0;
            }
            // The page's address, as the pane shows it, with any fragment
            // that names a page of the PDF.
            let pdf = parent.and_then(|(parent, parent_is_main)| {
                let response = self.pdf.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                agent::refused_pdf(&url, &parent, parent_is_main, response.as_ref()).map(|pdf| {
                    (
                        parent.clone(),
                        pdf.content_type.clone(),
                        pdf.user_agent.clone(),
                    )
                })
            });
            if let Some((url, content_type, ua)) = pdf {
                host::send(
                    Event::Pdf {
                        pane: self.pane.0,
                        url,
                        content_type,
                        user_agent: ua,
                    },
                    Vec::new(),
                );
            } else if user_gesture != 0 && is_redirect == 0 {
                host::send(
                    Event::Refused { pane: self.pane.0, scheme: wire::scheme(&url), popup: false },
                    Vec::new(),
                );
            }
            1
        }

        // An agent's pane hears its main frame's responses, to tell the UI
        // of a PDF it won't show. The person's hears of nothing except what is
        // refused or a loopback navigation waiting for Chromium to finish
        // clearing certificate exceptions: CEF gives a request that is heard
        // its cookies itself, even one a page makes of another site without
        // them. It asks here again where a request is redirected.
        fn resource_request_handler(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut cef::Request>,
            is_navigation: ::std::os::raw::c_int,
            _is_download: ::std::os::raw::c_int,
            _request_initiator: Option<&CefString>,
            _disable_default_handling: Option<&mut ::std::os::raw::c_int>,
        ) -> Option<ResourceRequestHandler> {
            let main = frame.is_some_and(|frame| frame.is_main() == 1);
            if !self.pane.1 {
                if is_navigation != 0 && main {
                    let waits = request.is_some_and(|request| {
                        host::waits_for_clear(&CefString::from(&request.url()).to_string())
                    });
                    return waits.then(WaitClearBuilder::new);
                }
                let refused = host::has_exceptions()
                    && request.is_some_and(|request| {
                        host::overreaching(&CefString::from(&request.url()).to_string())
                    });
                return refused.then(RefusedBuilder::new);
            }
            (is_navigation != 0 && main)
                .then(|| MainResponseBuilder::new(self.pdf.clone()))
        }

        // Said on CEF's IO thread of everything the page loads, by its address
        // alone. A proxy, and the schemes that sign the person in with this
        // computer's own account, get no answer.
        fn auth_credentials(
            &self,
            _browser: Option<&mut Browser>,
            origin_url: Option<&CefString>,
            is_proxy: ::std::os::raw::c_int,
            _host: Option<&CefString>,
            _port: ::std::os::raw::c_int,
            _realm: Option<&CefString>,
            scheme: Option<&CefString>,
            callback: Option<&mut AuthCallback>,
        ) -> ::std::os::raw::c_int {
            let known = text(scheme).is_some_and(|scheme| {
                ["basic", "digest"].iter().any(|known| scheme.eq_ignore_ascii_case(known))
            });
            let (Some(url), Some(callback)) = (text(origin_url), callback) else { return 0 };
            if self.pane.1 || is_proxy != 0 || !known {
                return 0;
            }
            let mut task = ChallengedBuilder::new(self.pane.0, url, callback.clone());
            post_task(ThreadId::UI, Some(&mut task));
            1
        }

        // Chromium asks only for the page a pane opens, and refuses the
        // certificate of anything else it loads.
        fn on_certificate_error(
            &self,
            _browser: Option<&mut Browser>,
            cert_error: Errorcode,
            request_url: Option<&CefString>,
            ssl_info: Option<&mut Sslinfo>,
            callback: Option<&mut Callback>,
        ) -> ::std::os::raw::c_int {
            if self.pane.1 || host::is_retiring(self.pane.0) {
                return 0;
            }
            let certificate = ssl_info
                .and_then(|info| info.x509_certificate())
                .and_then(|certificate| host::der(&certificate));
            let (Some(url), Some(certificate), Some(callback)) =
                (text(request_url), certificate, callback)
            else {
                return 0;
            };
            host::certificate_refused(self.pane.0, cert_error, &url, certificate, callback).into()
        }

        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Browser>,
            status: TerminationStatus,
            error_code: ::std::os::raw::c_int,
            error_string: Option<&CefString>,
        ) {
            host::dialog_gone(self.pane.0);
            host::drop_gone(self.pane.0);
            host::forget_sign_in(self.pane.0);
            let detail = text(error_string).unwrap_or_default();
            let reason = format!("the page's process ended ({:?}, code {error_code}) {detail}", status.as_ref());
            host::send(Event::Terminated { pane: self.pane.0, reason: reason.trim_end().to_owned() }, Vec::new());
        }
    }
}

/// The entries of a pane's history that CEF visited.
#[derive(Default)]
struct Visited {
    urls: Vec<String>,
    /// Where the pane is among them.
    current: usize,
    /// The title the page there wrote, or nothing.
    title: String,
}

#[derive(Clone, Default)]
struct Entries(Arc<Mutex<Visited>>);

impl Entries {
    /// CEF visits the entries before `navigation_entries` returns.
    fn take(&self) -> Visited {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

wrap_navigation_entry_visitor! {
    struct EntriesBuilder {
        entries: Entries,
    }

    impl NavigationEntryVisitor {
        fn visit(
            &self,
            entry: Option<&mut NavigationEntry>,
            current: ::std::os::raw::c_int,
            index: ::std::os::raw::c_int,
            _total: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let mut entries = self.entries.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = entry {
                entries.urls.push(CefString::from(&entry.url()).to_string());
                if current == 1 {
                    entries.current = index.max(0) as usize;
                    entries.title = CefString::from(&entry.title()).to_string();
                }
            }
            1
        }
    }
}

/// Sends the pane's session history, once its main frame has committed a
/// document.
fn send_history(pane: PaneId, browser: &BrowserHost) {
    if !host::has_committed(pane) {
        return;
    }
    let entries = Entries::default();
    let mut visitor = EntriesBuilder::new(entries.clone());
    browser.navigation_entries(Some(&mut visitor), 0);
    let Visited {
        urls: entries,
        current,
        ..
    } = entries.take();
    if !entries.is_empty() {
        let current = current.min(entries.len() - 1);
        host::send(
            Event::History {
                pane,
                entries,
                current,
                first: 0,
            },
            Vec::new(),
        );
    }
}

wrap_frame_handler! {
    struct FrameBuilder {
        pane: Pane,
    }

    impl FrameHandler {
        fn on_frame_detached(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>) {
            if let Some(frame) = frame {
                host::frame_detached(self.pane.0, frame);
            }
        }
    }
}

wrap_find_handler! {
    struct FindBuilder {
        pane: Pane,
    }

    impl FindHandler {
        fn on_find_result(
            &self,
            _browser: Option<&mut Browser>,
            _identifier: ::std::os::raw::c_int,
            count: ::std::os::raw::c_int,
            _selection_rect: Option<&Rect>,
            active_match_ordinal: ::std::os::raw::c_int,
            final_update: ::std::os::raw::c_int,
        ) {
            host::found(self.pane.0, active_match_ordinal, count, final_update == 1);
        }
    }
}

wrap_dialog_handler! {
    struct DialogBuilder {
        pane: Pane,
    }

    impl DialogHandler {
        fn on_file_dialog(
            &self,
            _browser: Option<&mut Browser>,
            _mode: FileDialogMode,
            _title: Option<&CefString>,
            _default_file_path: Option<&CefString>,
            _accept_filters: Option<&mut CefStringList>,
            _accept_extensions: Option<&mut CefStringList>,
            _accept_descriptions: Option<&mut CefStringList>,
            callback: Option<&mut FileDialogCallback>,
        ) -> ::std::os::raw::c_int {
            if host::is_retiring(self.pane.0) {
                if let Some(callback) = callback {
                    callback.cancel();
                }
                return 1;
            }
            // An agent opens no dialog on the person's desktop. One that
            // wants a page's file chooser intercepts it over DevTools, and
            // then this is never asked.
            if !host::driven(self.pane.0) {
                return 0;
            }
            eprintln!("cagents-browser: cancelled a file dialog in a pane an agent drives");
            if let Some(callback) = callback {
                callback.cancel();
            }
            1
        }
    }
}

wrap_jsdialog_handler! {
    struct JsdialogBuilder {
        pane: Pane,
    }

    // The UI shows the person their page's dialogs. Those in a pane an agent
    // drives never reach the person's desktop. While the agent is connected
    // they wait, as in any browser an agent drives over DevTools, for its
    // `Page.handleJavaScriptDialog`; otherwise CEF dismisses them, as it does
    // in every windowless browser.
    impl JsdialogHandler {
        fn on_jsdialog(
            &self,
            _browser: Option<&mut Browser>,
            origin_url: Option<&CefString>,
            dialog_type: JsdialogType,
            message_text: Option<&CefString>,
            default_prompt_text: Option<&CefString>,
            callback: Option<&mut JsdialogCallback>,
            _suppress_message: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if host::is_retiring(self.pane.0) {
                return 0;
            }
            let kind = match dialog_type {
                JsdialogType::ALERT => wire::DialogKind::Alert,
                JsdialogType::PROMPT => wire::DialogKind::Prompt {
                    text: text(default_prompt_text).unwrap_or_default(),
                },
                _ => wire::DialogKind::Confirm,
            };
            let origin = text(origin_url).and_then(|url| agent::page_origin(&url));
            let message = text(message_text).unwrap_or_default();
            callback
                .is_some_and(|callback| {
                    host::hold_dialog(self.pane.0, callback, kind, origin, message)
                })
                .into()
        }

        fn on_before_unload_dialog(
            &self,
            _browser: Option<&mut Browser>,
            _message_text: Option<&CefString>,
            is_reload: ::std::os::raw::c_int,
            callback: Option<&mut JsdialogCallback>,
        ) -> ::std::os::raw::c_int {
            if host::is_retiring(self.pane.0) {
                if let Some(callback) = callback {
                    callback.cont(1, None);
                }
                return 1;
            }
            let kind = wire::DialogKind::Leave { reload: is_reload != 0 };
            callback
                .is_some_and(|callback| {
                    host::hold_dialog(self.pane.0, callback, kind, None, String::new())
                })
                .into()
        }

        fn on_reset_dialog_state(&self, _browser: Option<&mut Browser>) {
            host::dialog_gone(self.pane.0);
        }

        fn on_dialog_closed(&self, _browser: Option<&mut Browser>) {
            host::dialog_gone(self.pane.0);
        }
    }
}

wrap_permission_handler! {
    struct PermissionBuilder {
        pane: Pane,
    }

    impl PermissionHandler {
        fn on_request_media_access_permission(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _requesting_origin: Option<&CefString>,
            _requested_permissions: u32,
            callback: Option<&mut MediaAccessCallback>,
        ) -> ::std::os::raw::c_int {
            if !host::driven(self.pane.0) {
                return 0;
            }
            // An agent's page gets no camera, microphone or screen.
            if let Some(callback) = callback {
                callback.cancel();
            }
            1
        }

        fn on_show_permission_prompt(
            &self,
            _browser: Option<&mut Browser>,
            _prompt_id: u64,
            _requesting_origin: Option<&CefString>,
            requested_permissions: u32,
            callback: Option<&mut PermissionPromptCallback>,
        ) -> ::std::os::raw::c_int {
            // Chromium asks about its clipboard only when a page calls the
            // clipboard's own methods around the frame's script, which
            // would read Chromium's clipboard rather than the system's,
            // and an allowance here would stay in the profile. The script's
            // reads are asked about in the UI instead.
            let clipboard = requested_permissions & PermissionRequestTypes::CLIPBOARD.get_raw() != 0;
            if !host::driven(self.pane.0) && !clipboard {
                return 0;
            }
            if let Some(callback) = callback {
                callback.cont(PermissionRequestResult::DENY);
            }
            1
        }
    }
}

wrap_context_menu_handler! {
    struct ContextMenuBuilder {
        pane: Pane,
    }

    impl ContextMenuHandler {
        fn run_context_menu(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            _model: Option<&mut MenuModel>,
            callback: Option<&mut RunContextMenuCallback>,
        ) -> ::std::os::raw::c_int {
            // The UI shows its own menu. Chromium's is never run: its
            // commands would use its own clipboard, not the system's.
            if let (Some(frame), Some(params)) = (frame, params) {
                host::context_menu(self.pane.0, frame, params);
            }
            if let Some(callback) = callback {
                callback.cancel();
            }
            1
        }
    }
}

/// The downloads under way in agents' panes, by pane and the download's id
/// there, with the paths they were given, which no other download may take
/// before its file exists.
static SAVING: Mutex<Vec<(PaneId, u32, PathBuf)>> = Mutex::new(Vec::new());

/// Downloads one agent's pane may have under way at once; a page starting
/// more has them cancelled, and other panes' downloads go on.
const SAVING_AT_ONCE: usize = 16;

/// Forgets what `pane` was saving once it closes, when Chromium stops
/// reporting on its downloads.
fn stop_saving(pane: PaneId) {
    SAVING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|(saving, ..)| *saving != pane);
}

/// The folder an agent's pages save downloads in: [`agent::DOWNLOADS_FOLDER`]
/// in the person's Downloads folder.
fn downloads_folder() -> Option<PathBuf> {
    let user = directories::UserDirs::new()?;
    let downloads = user
        .download_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| user.home_dir().join("Downloads"));
    Some(downloads.join(agent::DOWNLOADS_FOLDER))
}

wrap_download_handler! {
    struct DownloadBuilder {
        pane: Pane,
    }

    // A person's download waits for the UI to say where it goes: see
    // `crate::downloads`. An agent's is saved where it and the person find
    // it, unless it chose a folder through DevTools, whose setting Chromium
    // applies instead of this handler.
    impl DownloadHandler {
        // The binding's default refuses every download.
        fn can_download(
            &self,
            _browser: Option<&mut Browser>,
            _url: Option<&CefString>,
            _request_method: Option<&CefString>,
        ) -> ::std::os::raw::c_int {
            1
        }

        fn on_before_download(
            &self,
            _browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            suggested_name: Option<&CefString>,
            callback: Option<&mut BeforeDownloadCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(callback), Some(item)) = (callback, download_item) else { return 0 };
            let suggested = text(suggested_name).unwrap_or_default();
            if !self.pane.1 {
                return crate::downloads::before(self.pane.0, item, suggested, callback.clone()).into();
            }
            let Some(folder) = downloads_folder() else { return 0 };
            if let Err(error) = std::fs::create_dir_all(&folder) {
                eprintln!("cagents-browser: could not make {}: {error}", folder.display());
                return 0;
            }
            let id = item.id();
            let mut saving = SAVING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if saving.iter().filter(|(pane, ..)| *pane == self.pane.0).count() >= SAVING_AT_ONCE {
                // Handled, and the callback dropped unrun: cancelled.
                eprintln!("cagents-browser: cancelled a download beyond {SAVING_AT_ONCE} at once in an agent's pane");
                return 1;
            }
            let since = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let path = agent::download_path(&folder, &suggested, &format!("{id}-{since}"), |path| {
                path.symlink_metadata().is_ok() || saving.iter().any(|(.., taken)| taken == path)
            });
            saving.push((self.pane.0, id, path.clone()));
            drop(saving);
            callback.cont(Some(&CefString::from(path.to_string_lossy().as_ref())), 0);
            1
        }

        fn on_download_updated(
            &self,
            _browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            callback: Option<&mut DownloadItemCallback>,
        ) {
            let Some(item) = download_item else { return };
            if !self.pane.1 {
                crate::downloads::updated(self.pane.0, item, callback.map(|callback| callback.clone()));
                return;
            }
            if item.is_in_progress() == 1 {
                return;
            }
            // Done, cancelled or interrupted: its name is the file's now, or
            // free again.
            let id = item.id();
            SAVING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|&(pane, saving, _)| (pane, saving) != (self.pane.0, id));
        }
    }
}

/// A field's bounds from a focus message: four integers after its two flags.
fn field_bounds(arguments: &ListValue) -> Option<Rect> {
    (arguments.size() >= 6 && (2..6).all(|index| arguments.get_type(index) == ValueType::INT)).then(
        || Rect {
            x: arguments.int(2),
            y: arguments.int(3),
            width: arguments.int(4).max(0),
            height: arguments.int(5).max(0),
        },
    )
}

wrap_client! {
    struct ClientBuilder {
        pane: Pane,
        render: RenderHandler,
        life_span: LifeSpanHandler,
        load: LoadHandler,
        display: DisplayHandler,
        request: RequestHandler,
        frame: FrameHandler,
        dialog: DialogHandler,
        jsdialog: JsdialogHandler,
        permission: PermissionHandler,
        context_menu: ContextMenuHandler,
        download: DownloadHandler,
        find: FindHandler,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(self.render.clone()) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(self.life_span.clone()) }
        fn load_handler(&self) -> Option<LoadHandler> { Some(self.load.clone()) }
        fn display_handler(&self) -> Option<DisplayHandler> { Some(self.display.clone()) }
        fn request_handler(&self) -> Option<RequestHandler> { Some(self.request.clone()) }
        fn frame_handler(&self) -> Option<FrameHandler> { Some(self.frame.clone()) }
        fn dialog_handler(&self) -> Option<DialogHandler> { Some(self.dialog.clone()) }
        fn jsdialog_handler(&self) -> Option<JsdialogHandler> { Some(self.jsdialog.clone()) }
        fn permission_handler(&self) -> Option<PermissionHandler> { Some(self.permission.clone()) }
        fn context_menu_handler(&self) -> Option<ContextMenuHandler> { Some(self.context_menu.clone()) }
        fn download_handler(&self) -> Option<DownloadHandler> { Some(self.download.clone()) }
        fn find_handler(&self) -> Option<FindHandler> { Some(self.find.clone()) }

        fn on_process_message_received(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            source_process: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> ::std::os::raw::c_int {
            let (Some(frame), Some(message)) = (frame, message) else { return 0 };
            if source_process != ProcessId::RENDERER {
                return 0;
            }
            let Some(arguments) = message.argument_list() else { return 0 };
            let pane = self.pane.0;
            match CefString::from(&message.name()).to_string().as_str() {
                render::FOCUS_MESSAGE => {
                    let field = (arguments.bool(0) == 1).then(|| host::Field {
                        secure: arguments.bool(1) == 1,
                        bounds: field_bounds(&arguments),
                    });
                    host::focused_field(pane, CefString::from(&frame.identifier()).to_string(), field);
                }
                render::PASTED_MESSAGE => host::pasted(pane),
                // Only the main frame runs the scroll script, and a page
                // being left, whose renderer may still speak, is no longer
                // the browser's main frame.
                render::SCROLL_MESSAGE
                    if frame.is_main() == 1
                        && browser
                            .as_ref()
                            .and_then(|browser| browser.main_frame())
                            .is_some_and(|main| CefString::from(&main.identifier()).to_string() == CefString::from(&frame.identifier()).to_string())
                        && arguments.get_type(0) == ValueType::DOUBLE
                        && arguments.get_type(1) == ValueType::DOUBLE =>
                {
                    host::scrolled(pane, wire::Scroll { x: arguments.double(0), y: arguments.double(1) });
                }
                render::GUARDED_MESSAGE => {
                    host::guarded(pane, CefString::from(&frame.identifier()).to_string(), arguments.bool(0) == 1);
                }
                render::COPY_MESSAGE if arguments.get_type(0) == ValueType::STRING => {
                    host::copied(pane, frame, CefString::from(&arguments.string(0)).to_string());
                }
                render::PASTE_MESSAGE if arguments.get_type(0) == ValueType::INT => {
                    let frame_id = CefString::from(&frame.identifier()).to_string();
                    host::paste_requested(pane, frame_id, arguments.int(0), arguments.bool(1) == 1);
                }
                render::READ_MESSAGE if arguments.get_type(0) == ValueType::INT => {
                    host::read_requested(pane, frame, arguments.int(0));
                }
                _ => return 0,
            }
            1
        }
    }
}

/// The client for a pane; `agent` when it runs in an agent's profile, whose
/// navigation is limited to web pages and local files.
pub fn client(pane: PaneId, agent: bool) -> Client {
    let pane = Pane(pane, agent);
    ClientBuilder::new(
        pane,
        RenderBuilder::new(pane),
        LifeSpanBuilder::new(pane),
        LoadBuilder::new(pane),
        DisplayBuilder::new(pane),
        RequestBuilder::new(pane, MainPdf::default()),
        FrameBuilder::new(pane),
        DialogBuilder::new(pane),
        JsdialogBuilder::new(pane),
        PermissionBuilder::new(pane),
        ContextMenuBuilder::new(pane),
        DownloadBuilder::new(pane),
        FindBuilder::new(pane),
    )
}

/// The size of the page that checks GPU frames, in pixels.
pub const CHECK_SIZE: i32 = 64;

wrap_render_handler! {
    struct CheckRenderBuilder {}

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                *rect = Rect { x: 0, y: 0, width: CHECK_SIZE, height: CHECK_SIZE };
            }
        }

        fn screen_info(
            &self,
            _browser: Option<&mut Browser>,
            screen_info: Option<&mut ScreenInfo>,
        ) -> ::std::os::raw::c_int {
            let Some(screen_info) = screen_info else { return 0 };
            screen_info.device_scale_factor = 1.0;
            screen_info.rect = Rect { x: 0, y: 0, width: CHECK_SIZE, height: CHECK_SIZE };
            screen_info.available_rect = screen_info.rect.clone();
            1
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            _buffer: *const u8,
            _width: ::std::os::raw::c_int,
            _height: ::std::os::raw::c_int,
        ) {
            if type_ == PaintElementType::VIEW {
                host::check_drew_in_memory();
            }
        }

        fn on_accelerated_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            if let Some(info) = info.filter(|_| type_ == PaintElementType::VIEW) {
                host::check_drew(info);
            }
        }
    }
}

wrap_life_span_handler! {
    struct CheckLifeSpanBuilder {}

    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                host::check_created(browser.clone());
            }
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            host::check_closed();
        }
    }
}

wrap_load_handler! {
    struct CheckLoadBuilder {}

    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            _browser: Option<&mut Browser>,
            is_loading: ::std::os::raw::c_int,
            _can_go_back: ::std::os::raw::c_int,
            _can_go_forward: ::std::os::raw::c_int,
        ) {
            if is_loading == 0 {
                host::check_loaded();
            }
        }
    }
}

wrap_client! {
    struct CheckClientBuilder {
        render: RenderHandler,
        life_span: LifeSpanHandler,
        load: LoadHandler,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(self.render.clone()) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(self.life_span.clone()) }
        fn load_handler(&self) -> Option<LoadHandler> { Some(self.load.clone()) }
    }
}

/// The client of the browser that checks, before any pane opens, whether
/// Chromium draws GPU frames here: see [`host::check_frames_here`].
pub fn check_client() -> Client {
    CheckClientBuilder::new(
        CheckRenderBuilder::new(),
        CheckLifeSpanBuilder::new(),
        CheckLoadBuilder::new(),
    )
}
