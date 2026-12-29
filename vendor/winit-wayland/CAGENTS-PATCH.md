# Wayland event-loop patches

Source: https://github.com/pop-os/winit/tree/71ce08c043814514a8fd92d9d0599f115ae854e8/winit-wayland
License: Apache-2.0 (LICENSE copied from the upstream root).

The final run_on_demand cleanup only needs to transmit queued window destruction
requests. Flush them without adding a display.sync acknowledgement roundtrip.
Retain the original roundtrip fallback if flushing fails (including socket
backpressure), preserving its previous error/cleanup behavior. Normal application,
GPU, browser surface, LSP, and persistence cleanup are unchanged.

Both the Winit and iced SCTK dispatch loops watch for a writable socket after
`flush()` returns `WouldBlock`. They retry when the compositor drains the socket
and remove write interest when pending requests have been sent. The external
pump notifier also watches for writes while requests are pending. A fatal
connection error exits the Winit loop with the I/O errno or `EPROTO` for a
protocol error, including when calloop discovers the failure during dispatch.
`mise run test:contracts -- --test wayland_flush` exercises the shared dispatch
against a private socket pair.

Create the client-side decoration frame when a window first enables
decorations. An undecorated window can open without waiting for Adwaita to
read the color scheme and button layout from the desktop settings portal.

`connect_over` has the event loop use a connection the application was started
with. cagents' window keeper (`crates/cagents-window-keeper`) is the compositor
of such a program.

A window opened both maximized and full screen asks for both, so that it is
maximized again once it leaves full screen.

`WindowExtWayland::request_redraw_ahead` requests a redraw that does not wait for
the outstanding frame callback, and `awaits_frame_callback` says whether there is
one. The callback stays outstanding, so other redraws keep the compositor's pace.
iced-winit uses it for keys and clicks (`frame_pacing`).

Cargo.toml expands the upstream workspace metadata/dependencies. Shared dpi,
winit-core and winit-common stay on the original pinned COSMIC dependency graph.
Remove this override when the pinned upstream includes equivalent cleanup,
backpressure handling, lazy decoration setup, redraws that go ahead and a way to
hand it a connection.
