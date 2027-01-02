# Iced native shell backports

Sources copied from libcosmic caec74c2559924443f12fc6faf97a5bcefe6271d,
iced/winit. The standalone manifest preserves that revision's dependencies.

The pinned shell created AccessKit adapters but never published its widget
snapshots. This patch forwards native window events, uses the same root ID for
activation and updates, tracks activation per window, and publishes the current
widget tree and semantic focus after drawing. The root transform maps logical
widget coordinates to native window coordinates. Accessibility focus requests
use the existing widget focus operation. Snapshot work runs only while assistive
technology has activated that window.

The app also uses an accessibility-preserving copy of Iced Responsive in
crates/cagents-ui/src/ui_controls/responsive.rs and forwards transcript wrapper nodes. Remove
these backports when the pinned dependency provides equivalent behavior.

`Proxy::send_action` wakes the native event loop (`EventLoopProxy::wake_up`)
after queuing a direct `UserEvent`. Callers outside the backpressured proxy
worker — `Shell::request_redraw` and `Shell::invalidate_layout` (used by
`iced_wgpu`'s background raster-image upload worker once an image over 2 MiB
finishes uploading), `Proxy::send`, and `debug::on_hotpatch` — otherwise left
queued actions unread while the event loop slept in `ControlFlow::Wait` until
an unrelated native event arrived (#3518). The `proxy_wakeup` contract in
`cagents-iced-contracts` covers this. Remove this backport when the pinned
dependency wakes the event loop from `Proxy::send_action`.

The pinned window_clipboard revision returns no raw MIME data on X11. The
clipboard bridge therefore uses its existing public X11 Context for bounded
selection reads on actual Xlib/Xcb windows. It negotiates TARGETS in requested
MIME order and supports direct/ICCCM INCR transfers, with a fresh requestor per
read, a 16 KiB TARGETS cap, 32 MiB payload cap, and one three-second selection
owner deadline. Property lengths are checked before fetching bytes; malformed,
changed-owner and stalled transfers are refused. Remove this fallback when the
pinned backend provides equivalently bounded raw X11 reads. The ignored
raw_selection_fixture test pairs with a real private X11 owner for direct, INCR
and malformed-transfer coverage.

Clipboard actions and widget paste requests both complete asynchronously.
Wayland uses the patched Smithay worker directly so reads, ownership changes and
drag-and-drop share a connection without holding window_clipboard's synchronous
read lock. X11 selection reads own short-lived off-thread requestors. A completed
widget read wakes its originating window, including when the renderer would
otherwise retain its last frame. Missing representations remain empty results.
A failed transfer also emits a clipboard failure event for the application's
notice surface.

The shell also discarded whether a write succeeded. `write_if_result` and
`write_data_if_result` in iced_runtime report it to the task that wrote: a
Wayland client without keyboard focus may not set the clipboard, and
window_clipboard takes only text on X11 and macOS.

Where the system lets a window choose its place, one that would open partly
beyond the monitors opens wholly on one of them, and none opens larger than its
monitor, whatever its smallest size is otherwise. The application remembers its window's size and place, and that monitor
may be gone or have fewer pixels by then. X11 monitors that scale differently
share no logical coordinates, so the window manager places the window there. A
rotated X11 monitor counts with the size it has unrotated, which is all winit
tells.

The shell shows a window only once it is created, and X11 window managers
disregard a request to maximize one that isn't shown yet, so the shell repeats
it then.

On X11 `GetMode` answers with the full screen state the window manager has given
the window. Upstream answers with what the application asked for last, whatever
the window manager has done since. `x11_visibility` also watches `_NET_WM_STATE`
for `_NET_WM_STATE_MAXIMIZED_HORZ`, `_NET_WM_STATE_MAXIMIZED_VERT`, and
`_NET_WM_STATE_FULLSCREEN` transitions (ignoring unrelated state churn such as
`_NET_WM_STATE_FOCUSED`) and broadcasts `window::Event::StateChanged`, so a
state change that keeps the window's size is not missed. When an X11 window
opens full screen with a validated specific position (`X11RestoredFullscreen`),
leaving that first full screen into a non-maximized window moves it back to its
saved position if the current monitor still contains it, because X11 window
managers may otherwise place a window created directly in full screen at the
monitor's corner. The `window_visibility` contract in `cagents-iced-contracts`
covers `visibility::X11FillState` and `visibility::X11RestoredFullscreen`.

The pinned shell kept an already-elapsed `WaitUntil` deadline whenever a later
one was requested, because it always preferred the earlier deadline. A redraw
scheduled with `RedrawRequest::At` while an older deadline was still the event
loop's control flow therefore left the loop polling with a zero timeout until
the new deadline arrived: one timed animation held the UI thread busy for most
of every interval between its frames. An elapsed deadline is no longer pending
and now yields to the requested one; pending deadlines keep their precedence.
Remove this backport when the pinned dependency merges control flow the same way.

The client-side resize border no longer covers edges that the compositor reports
as tiled. xdg-shell describes a tiled edge as adjoining another part of the
compositor's layout, so a client should not offer resizing there. Without this
check, the border took presses from content at those edges, such as the
scrollbar of a pane at the window's right edge, in tiled niri and COSMIC
windows. Maximized and fullscreen windows still have no border, and floating
windows keep it on every edge. A press is located by its own position and
checked against the current window state, because the pointer can re-enter the
window without moving and the state can change under a still pointer. The border
is scaled by the window's current scale factor on every event, so it follows the
window between outputs. Remove this backport when the pinned dependency honors
tiled edges.

The resize border no longer consumes pointer motion. The pinned shell consumed
every motion that moved the pointer onto the border, along it to another edge,
or off it, so the application's pointer stayed where it was before that motion.
When a motion leaving the border came to rest on content, that content showed
no hover until the pointer moved again. Now only the left-button or touch press
that starts a resize is consumed, and every motion reaches the application.
While the pointer is on the border, the window keeps the border's cursor rather
than the widgets'; once the pointer leaves it for content, the widgets' cursor
is shown again. Entering the window places the pointer without a motion, so an
entry counts as one: the pointer can come in over the border, and an
interactive resize hands it back on the edge it dragged. Leaving the window
changes nothing, so a pointer that comes back where it left keeps its cursor.
The tests in `drag_resize.rs` drive the border with winit's own events. Remove
this backport when the pinned dependency passes border motion through.

The resize border leaves a scrollbar its scroller. Widgets report the new
`mouse::Interaction::Scroller` while the pointer is over the scroller of a
scrollbar or drags it. A mouse press then reaches the application even where
the border lies over the scroller, and the ordinary cursor shows there rather
than the border's. So a scrollbar can lie against the window's edge, and the
rest of that edge still resizes the window. A corner resizes even over a
scroller that ends there, as nothing else does what it does. A touch has no
pointer over anything before it lands, so one on the border always resizes.
`a_scroller_under_the_border_keeps_its_press` tests it.

Accessibility nodes can stay in the tree while hidden, as a wrapper's clipped
content does: an offscreen workspace pane, or the lines a folded message cuts.
A native Focus request now reaches the widget focus operation only when its
target is present and not hidden, so a stale request cannot focus a control the
reader cannot see. Published snapshots report the window as focused while the
focused widget's node is hidden; the widget keeps its focus, and the node's
identity is published again once it is visible. Remove this backport when the
pinned dependency treats hidden nodes the same way.

The shell reports each presented frame to an observer the application can
install through `iced_runtime::frame::observe`, a module this patch adds to the
vendored runtime. The event loop times its handling of each event and, on a
successful presentation, reports the work since the previous one and the
interval between them. Without an observer, which is the case unless the
application's development UI trace is enabled, no clock is read. With an
observer, the shell also brackets each presentation with
`iced_graphics::present::begin` and `end` (vendor/iced-graphics), so the
observer can read how long presenting the frame took and which part of it
waited. The shell timestamps non-synthetic, non-repeating key presses when
winit delivers them. The frame observer receives those timestamps only after
the corresponding input batch is dispatched, so a redraw before dispatch
cannot complete the measurement; that frame reports how many keys it missed
instead. Cagents logs arrival-to-presentation as
`ui-trace latency key press queued MS` and retains `ui-trace latency key press MS`
for widget-handling start to presentation. Keys delivered directly to Wayland
popups through SCTK can still have the widget timing. The key arrival hook skips
the clock read without an observer. Remove this when the pinned dependency offers
equivalent frame timing.

A window whose widgets asked for animation frames
(`Shell::request_animation`, see `vendor/iced-core/README.cagents.md`) gets
them without drawing its widgets. When a frame arrives and nothing but the
animation asked for it, the shell presents the renderer's retained drawing
again: it dispatches no redraw event to the widgets, collects no overlays,
draws nothing, publishes no accessibility snapshot and draws no preedit, but
it still broadcasts the redraw event to subscriptions and reports the frame
to the frame observer. A frame draws the widgets instead when the interface
is not exactly as it was last drawn (`UserInterface::is_drawn`: an event, an
operation, a rebuild or a relayout reached it), when a widget's redraw
request is due, when `RedrawAll` asked for one (as the graphics shell does
after loading an image), or when accessibility was just enabled; each of
these sets the window's `needs_draw`. Every drawn frame replaces the
window's animation request with the one its widgets made on that frame's
redraw event. After each presented frame the window asks for the next
animation frame: at once for `EveryFrame`, which the compositor's frame
callbacks pace, or after the interval for `Every`. Timed animation frames
join widget redraws in the event loop's deadline. An accessible window
finds its focused widget for the tree, an operation, before drawing rather
than after, so the draw leaves the interface drawn. Remove this with the
iced-core change.

This standalone package is not a workspace member and does not see the root
manifest's patches. Run its tests against the vendored packages with a Cargo
configuration that repeats the root `[patch]` entries as absolute paths, for
example:

```sh
cargo test --manifest-path vendor/iced-winit/Cargo.toml --features a11y \
  --config /path/to/patches.toml -- accessibility_focus_tests a11y::tests
```

Its lockfile and `target/` directory are local test output.

## The per-batch resize request stays out of subscriptions (#3644)

On Wayland the shell appends a synthetic `RequestResize` to window event
batches by default so autosized widgets report their size. Cagents disables
this for its regular windows through `Settings::request_resize_events`.
Model messages can then rebuild the view without a preceding widget event
and overlay walk. Windows already marked for content-driven sizing keep
the probe. The synthetic event stays out of subscriptions, while resize
requests from a surface configure reach them. See
`vendor/iced-futures/README.cagents.md`.

## SCTK dispatch and socket backpressure (#3732, #3753)

The SCTK thread uses Winit's shared flush helper to retry buffered requests
when the Wayland socket becomes writable. On a fatal dispatch error the thread
logs the error and stops. A failed Wayland connection fails every later
dispatch immediately, so retrying would spin and flood the log while the app
shuts down. A queue error on a healthy connection still allows dispatch to
continue. Surfaces can still be dropped after the action channel closes.

A surface that sizes itself to its widgets, as libcosmic's `autosize` asks,
is now asked for its size in physical pixels, rounded up from the widgets'
own, on every update as on the Wayland surface paths. The pinned shell asked
in logical pixels truncated to whole ones there, which a popup takes as the
compositor's logical pixels and so without the application's scale factor.
At an interface scale other than 1 the two requests disagreed, and the
surface was resized back and forth on every event, which held the UI thread
reconfiguring it. Remove this backport when the pinned dependency sizes the
surface the same way on both paths.

The shell moved and resized popups with `xdg_popup.reposition`, and marked a
replaced popup's positioner reactive, both of which came with version 3 of
xdg_wm_base, whatever version it had bound. On an older compositor either
request is a protocol error, which ends the connection. The shell now records
the bound version and sends them only when it is 3 or later. Elsewhere a
`Reposition` action does nothing, and a resized popup takes its new size where
it was first placed, without being slid or flipped again;
`platform_specific::popups_reposition` tells the application so, so it can
close a popup it would have moved. Remove this backport when the pinned
dependency checks the version itself.

## One update batch per winit iteration

The SCTK thread queued an `AboutToWait` for the shell on every turn of its loop,
including turns that read nothing for it. The shell drains its queue inside one
winit callback, so each of them that found a message waiting ran another update
batch before winit could deliver the next redraw or key.

`handoff::hand_over` now queues only what a turn read and then wakes winit once
for all of it. Winit ends each iteration with its own `about_to_wait`, which is
the only source of `Event::AboutToWait`. `crates/iced-contracts/tests/platform_handoff.rs` covers
the hand-over; `Control` having no variant that runs a batch covers the rest.

## Popups that take their toplevel's keys without a grab

While a grabbing popup is open, keys delivered to its toplevel go to the
popup (`keyboard_grab.rs`), since compositors move the keyboard focus to it
late or not at all. A popup can now ask for the same routing without a
compositor grab, through `SctkPopupSettings::takes_keyboard` (see
`vendor/iced-runtime/README.cagents.md`). A grab needs the serial of a press
still held or of a key, and a button acts as its press is let go of, so a
popup a button opens can't grab reliably; cagents' chrome popups take the
keyboard this way instead. The toplevel keeps the keyboard focus and still
sees modifier changes. `popup::Action::TakeKeyboard` (`commands::popup::take_keyboard`)
starts the routing for a popup created without it: cagents' dialogs, whose
copy in the toplevel holds the focus until the popup has opened and the
focus has moved to it, so no key typed meanwhile is lost. `platform_specific::popups_available` tells the
application whether the shell bound xdg_wm_base, and so can show popups at
all. Remove this when the pinned dependency offers equivalent routing.

A screen reader hears focus only from the surface that says it is focused, so
a popup the toplevel's keys are routed to says so in the toplevel's stead for
as long as either has the platform's keyboard (`a11y::HostFocus`,
`Control::RoutesKeyboard`), and the last of several does. Without that a
reader stayed on the control behind a dialog or the command palette. On
Wayland, SCTK `KeyboardEventVariant::Enter` and `Leave` report non-subsurface
surface keyboard focus straight to `a11y::HostFocus` through
`Control::KeyboardFocus`, without emitting a general `WindowEvent::Focused(false)`
to the application, so a grabbing popup and its window's stand-in lose reader
focus as soon as the keyboard leaves the popup or the popup closes. In a tree,
an open list inside a modal dialog holds the reader's focus rather than the
dialog (`modal_focus`).

The runner drops the application's `run_instance` future when it completes and
then ignores further events, including those `process_event` delivers to
itself while polling. An event delivered between that completion and the event
loop's own exit, as during shutdown, otherwise polled the finished
`async fn` again and aborted the process with "`async fn` resumed after
completion" after the session had already been saved. Remove this backport
when the pinned dependency fuses the instance future.

## Popups clear to transparent

The application's style is one for every surface, and libcosmic's makes the
background opaque while the main window is maximized. Popups took that
style, so a popup cleared to the window's opaque background. A small
popover's corners showed it, and a cagents dialog, a popup as large as the
window with a translucent scrim, hid the whole window behind that scrim:
the reader saw an opaque near-black backdrop. A popup's state is now marked
as an overlay, and `State::background_color` returns transparent for it;
the toplevel keeps the application's style. Remove this backport when the
pinned dependency styles surfaces separately.

The pinned shell drew and presented a window that the platform reported as
occluded: minimized, fully covered, or on another desktop or space. On macOS
and X11, where no frame callback throttles such a window, an activity spinner
kept presenting frames nobody could see, every streamed update drew and
presented the whole window. Once a window has presented, it now skips its
frames while occluded or hidden and lets its animations and timed redraws lapse
rather than waking the event loop; when it goes from occluded or hidden to
visible it draws in full, and its widgets renew their requests. Program updates
and window-state synchronization (such as OS window titles) still run while a
window is occluded or hidden, while rebuilding its `UserInterface`
(`program.view`, `UserInterface::build`, and drag-destination registration) is
deferred by parking its `user_interface::Cache` until the window becomes
visible again or receives an event, accessibility request, or `Action::Widget`
operation (#8171). A window that has never presented still draws its first
frame, which builds its interface, because first-frame observers such as the
update probe wait for a present even when the app opens hidden, behind a locked
screen or on another space.

On X11, compositing window managers redirect even depth-24 windows offscreen
and withhold `VisibilityNotify`, and `winit-x11` ignores `_NET_WM_STATE`
property changes and `UnmapNotify`. `x11_visibility` lazily starts one
event-driven `x11rb` watcher thread on the first X11 window, selects
`PROPERTY_CHANGE | STRUCTURE_NOTIFY` on each watched window ID, blocks in
`poll(2)` with zero timers or UI-thread X11 roundtrips, and reports
`_NET_WM_STATE_HIDDEN` and unmapped transitions into `visibility::Visibility`
(`set_hidden`). On Wayland, macOS, and Windows no watcher thread starts.
`platform_specific::is_x11` records whether winit's active event loop
connected to X11 so the application can create depth-24 opaque X11 windows
(which receive `VisibilityNotify`) without disturbing Wayland's transparent
surfaces. The rules are `visibility::Visibility` and
`visibility::X11HiddenState`, covered by the `window_visibility` contract in
`cagents-iced-contracts`. Remove this backport when the pinned dependency
stops drawing occluded and X11-hidden windows.

## Trackpad scroll deltas are logical (#7915)

winit's macOS, Wayland and web backends report a precise (trackpad) scroll
delta in physical pixels, scaled up from the platform's logical delta; its X11
and Windows backends report only line deltas. The pinned shell passed the
physical value through as iced's `ScrollDelta::Pixels`, which widgets treat as
logical, like every position iced reports. On a 2x display, such as every
Mac's built-in display, content scrolled twice as far as the fingers moved.
`conversion::scroll_delta` now divides a pixel delta by the window's scale
factor, the one pointer positions use; line deltas pass through unchanged.
The SCTK popup and layer-surface path already reported the compositor's
logical delta. Consumers that need device pixels, such as the embedded
browser, multiply by their own scale factor. The `scroll_delta` contract in
`cagents-iced-contracts` covers the conversion. Remove this backport when the
pinned dependency converts pixel deltas to logical ones.

## Animation frames follow the display

An animation that asks for every frame requested its next redraw as soon as
a frame was presented. Only Wayland's frame callbacks and the web's
animation frames hold such a request until the display can show it. The application's surfaces do
not wait for the display either: `vsync` is off, so wgpu presents with
`AutoNoVsync`, and on macOS the `CAMetalLayer` has `displaySyncEnabled`
off. Elsewhere the animation therefore ran as fast as the window could draw.
An activity spinner on a 60 Hz MacBook display presented about 250 frames a
second, and the UI and WindowServer each spent about half a core on frames
the display never showed. X11 and Windows windows take the same path.

`frame_pacing` now decides how a window's frames wait. Wayland and the web
keep the immediate request, but for what follows on
[Wayland](#a-key-goes-ahead-on-wayland). Everywhere else, including macOS, X11 and
Windows, the window's `Pacer` admits at most one frame per refresh on a grid
of the display's refresh intervals, plus one more for input and one more again for its answer.
Every redraw a window asks for (animation frames, timed widget redraws,
application updates such as streamed content, input and resizes) goes
through `Window::request_frame`, so none presents between refreshes. A frame the
pacer holds back is due at the next refresh on the grid. The window
schedules it with its timed redraws and asks winit for it when it is due.
Frames due on the grid keep its phase, so wake-up latency does not
accumulate. A frame asked for an interval or more after the last one, the
first after a pause or after a slow frame, starts at once and starts a new
grid. Input is a key press, IME, click, scroll, gesture, drag, drop or resize.
Hovering, moving the window and focus changes keep the display's pace. The
first input in each refresh therefore still presents at the next refresh,
beside at most one other frame; later input in the same refresh, such as a
scroll reporting faster than the display, waits one refresh. For 100 ms
after a key, IME text or a click is handled, frames asked for may also take
the answer frame, until two have started: the input's own, and one for an
answer that arrives later, such as a terminal's echo of a key or a key the
application handles in its update. Animation frames never count; other
frames asked for in that time do. Releasing a key is not input. The interval is looked up again when the window moves,
changes scale, gains focus or becomes visible. Presentation is unchanged.

The grid is kept by the clock, not by a `CADisplayLink`. With display sync
off, WindowServer composites each present as it arrives, and the link's
callbacks follow those composites rather than the display. On a 60 Hz
MacBook they came 8 to 25 ms apart, so frames paced by the link kept about
68 a second unevenly spaced. Turning display sync on instead made the next
drawable's acquire block the UI thread for most of a refresh.
`window::State::update` returns whether a theme change must redraw the
window instead of asking winit directly. Remove this backport when the
pinned dependency paces frames itself.

## A key goes ahead on Wayland

winit holds a Wayland window's redraws until the compositor calls back for the
last frame presented, which it does once that frame is shown. While a spinner
turns, there is nearly always such a frame, so a key's frame started at the next
refresh and was shown at the one after.

The compositor shows the last frame it was given, so a frame for a key, IME text
or a click, and one more for its answer, now start at once and take the place of
the one not shown yet. `PlatformPacer` counts them as the `Pacer` does, up to
two in a refresh. A scroll, drag or resize still waits: its events come about as
often as the display refreshes, and would have every refresh drawn twice.
Hovering and content wait as before, and so does everything where presenting
waits for the display, as OpenGL does, and in popups, menus and dialogs, whose
surfaces the shell opens itself. winit-wayland's
`WindowExtWayland::request_redraw_ahead` is ours, and so has to stay when either
crate is updated.

## One interface per frame

The pinned shell built and laid out every window's interface after every batch
of messages, and then asked for a frame. Messages arrive on their own time, so
a window following several agents built its interface several times for a frame
that showed only the last. An update now parks the `user_interface::Cache` of
each window, as #8171 does for one that cannot be seen, and the interface is
built by whatever needs it first: the window's redraw, which the update still
asks for at once, input, a widget operation or an accessibility request.
Nothing waits for a timer, so an update is on screen in the same frame as
before. That covers a window that has yet to present: an application that
restores a large workspace is sent hundreds of messages before its first frame.
Only a window whose surface takes its size from its content is still rebuilt
with the update (`visibility::Visibility::defers_interface`), since it has to
lay out before the surface can be resized. On Wayland, a compositor that
withholds frame callbacks from a window it does not show now also spares it the
rebuilds. The `window_visibility` contract covers the rules. Remove this
backport when the pinned dependency builds interfaces per frame.

The warning about repeated layout invalidation names the code that asked for the
last one; see "What invalidated a layout" in `vendor/iced-core/README.cagents.md`.

## Command chords type nothing on macOS

AppKit reports the letter of a Command chord as the event's characters, and the
conversion passed it on as typed text, so a chord no shortcut claimed typed its
letter into a focused `TextEditor`. `conversion::types_text` drops the text of
a key pressed with Command there. Text composed with Option is kept. Remove
this when the pinned dependency does the same.

## Option in a terminal on macOS

`option_key` decides whether Option is Alt in a terminal, by Ghostty's default
and one more layout: on U.S., U.S. International and ABC, which Ghostty leaves
out and other projects' key maps treat as U.S., it is; on every other layout it
types the layout's further characters, such as `{` on a German one. The shell
reads the layout as Option goes down and as a window gains the keyboard. While a
widget with the `Terminal` input purpose has the keyboard and Option is Alt, the
window's winit `OptionAsAlt` is `Both`, so that a key reports the text it types
without Option and Option+E or Option+N starts no accent. Other text fields keep
macOS's own behavior. The `option_key` contract in `cagents-iced-contracts`
covers the layouts. Remove this when the pinned dependency offers the same
choice per widget.

## A lost graphics device closes no window

The pinned shell panicked when a surface ran out of memory, and wgpu ended the
application for every other failure of the device. On
`SurfaceError::OutOfMemory` or `DeviceLost` the event loop now makes another
compositor, gives each window a new surface and renderer, and has it draw in
full. It asks for wgpu by name: libcosmic's renderer would otherwise fall back
to drawing in software, until a restart, and a canvas cached for the GPU panics
when drawn that way. The application's state is untouched. `recovery::Recovery` decides when:
at once, then after one second, doubling to thirty, while that fails or the
replacement is lost within a minute. Windows show their last frame meanwhile
and keep handling input. The lost compositor stays until then, so that a window
or popup opened in between has something to be created with; it is repaired
with the rest. `graphics_recovery` in `crates/iced-contracts` covers the timing.
Remove this when the pinned dependency replaces a lost device.
## A window opened hidden stays off the screen on Wayland

`window::Settings::visible` had no effect on Wayland, which has no hidden
windows: a toplevel is on the screen from its first frame on. A window opened
with it off now has its surface and renderer made and draws nothing until
`window::set_mode` shows it, and it then appears with its first frame, on every
platform. The window that takes over from another version's opens this way, so
that making the graphics device is over before it is asked to appear. On X11 it
asks to be maximized then, as window managers disregard that before. The
`window_visibility` contract covers the rule. Remove this when the pinned
dependency can hold back a window's first frame.

## Sanitized AccessKit snapshots

`a11y::tree_update` validates emitted node graphs on a single-`FxHashSet`
fast path and, when an anomaly is present, sanitizes the graph from the window
root before handing a `TreeUpdate` to AccessKit—keeping the first node for each
`NodeId` and pruning duplicate children, cycles, dangling child IDs, and
unreachable orphans (falling focus back to the window root if needed). Ordinary
valid snapshots take the fast path with one pre-sized `FxHashSet` and no node
copies or map rebuilds. This guards against
`accesskit_consumer::tree::State::update` panicking on duplicate child IDs.
Covered by `a11y::tests` in `vendor/iced-winit/src/a11y.rs`. Remove this
backport when the pinned dependency guarantees valid AccessKit snapshots.

## Holding and replaying user input while a window stands still

While an application holds input through `iced_runtime::window::hold_input`
(used when a window stands still during a version hand-over and queues its
application messages), `input_hold::InputHoldQueue` holds keyboard, pointer,
touch, input-method, drag-and-drop, file-drop, focus/unfocus and accessibility
events in arrival order with each event's cursor position (coalescing
consecutive `CursorMoved` events per window) rather than dispatching them
against frozen application state, and notifies the registered observer of each
held event so the application can withdraw the hand-over at once. Non-input
window lifecycle events (such as close, resize, move and occlusion) still pass
through. Once `iced_runtime::window::release_input` is called, pending
application messages settle first and each held event is replayed in order,
running `update` and rebuilding the view between events that produce messages
so controlled one-line text inputs keep every keystroke, edit and submission
rather than overwriting earlier keys with the last one. Covered by
`input_hold` in `crates/iced-contracts`. Remove this when the pinned dependency
offers equivalent held-input replay.

## Deferring `window::Action::Maximize` on withheld X11 windows

X11 window managers ignore `set_maximized(true)` on unmapped windows. When
`window::Action::Maximize` runs on a window that is still withheld
(`visibility.is_withheld()`, as during a version takeover whose window opens
before the previous window lets go and applies saved placement afterwards),
`maximize_when_shown` records the requested state so it is applied once the
window becomes visible with its first frame. Remove this when the pinned
dependency preserves maximize requests across unmapped X11 windows.

## Skip unchanged DnD destination registrations

`build_user_interface` previously called `clipboard.register_dnd_destination` on
every rebuild that had any drag-and-drop destination, even when the rectangles
were identical to the previous frame, and never updated
`prev_dnd_destination_rectangles_count`. Each window now keeps a
`dnd_cache::DndRectanglesCache` of its last registered destination rectangles
(skipping collection while the clipboard is unconnected and invalidating on
clipboard reconnect or explicit `RegisterDndDestination`), calling
`clipboard.register_dnd_destination` only when the destination list changes.
Covered by `dnd_registration` in `crates/iced-contracts`. Remove this when the
pinned dependency diffs DnD destination registrations itself.
