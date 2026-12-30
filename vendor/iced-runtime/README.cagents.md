# Iced runtime pointer dispatch patch

Source: `iced/runtime` from [pop-os/libcosmic](https://github.com/pop-os/libcosmic/tree/caec74c2559924443f12fc6faf97a5bcefe6271d/iced/runtime), revision `caec74c2559924443f12fc6faf97a5bcefe6271d`. Upstream MIT license is included. The manifest is normalized to retain the same pinned dependency graph outside the upstream workspace.

Cagents issue #416: Winit queues input until `AboutToWait`, then supplies the window's final cursor position for the entire batch. An earlier press can consequently target a later pointer position, including another tab's close button.

`src/user_interface.rs` replays cursor movement and leave events in order for both overlays and base widgets. The previous cursor survives cache rebuilds and relayouts, so a batch beginning with a button event uses the preceding batch's position. Overlay masking is evaluated per event; hover feedback still uses the final cursor. If a new interface receives a press before its first position event, its location is unknown and cannot activate an unrelated later target.

Regression tests run through `UserInterface::update` in `crates/cagents-ui/src/reorder.rs` and `crates/cagents-ui/src/ui_controls.rs`, covering complete batched drags/clicks, rebuilds, and overlay crossing. Direct widget-event tests alone cannot reproduce the dispatch bug. Remove this patch when the pinned upstream runtime preserves equivalent per-event positions.

`src/frame.rs` adds the frame-timing hook the vendored shell reports presented frames through; see `vendor/iced-winit/README.cagents.md`. `after_next` there runs something once after a window's next frame, on the thread that runs the windows.

`window::open_in_background` keeps a program that starts on macOS from coming to the front; the shell asks `opens_in_background` as it makes its event loop.

`window::hold_input`, `window::release_input`, `window::is_holding_input`, and `window::observe_held_input` let the application tell the shell to hold user interaction events while a window stands still for a hand-over rather than dispatching them against frozen application state. While held, each event notifies the registered observer; once released, the shell replays held events in order with updates and view rebuilds in between. See `vendor/iced-winit/README.cagents.md`.

## Whether the last drawing still shows the interface (#3581)

`UserInterface::is_drawn` reports whether the last `draw` still shows the
interface: no event or `operate` call has reached it since, and it has not
been rebuilt or relaid out (both build a new interface). `State::Updated`
also carries the `window::AnimationRequest` the widgets made during the
update. The shell uses both to present the renderer's retained drawing for
an animation frame instead of updating and drawing every widget; see
`vendor/iced-core/README.cagents.md`, "Animation frames that only present".
Any event marks the interface undrawn, even one no widget redraws for, so a
widget that changes its look without asking for a redraw is still drawn on
the next animation frame, as it was before. Remove this with the iced-core
change.

## A popup that takes the keyboard without a grab

`SctkPopupSettings` gains `takes_keyboard`: whether the popup gets the keys
its toplevel receives while it is open, as a grabbing popup does, without an
`xdg_popup.grab`. The shell's half is in `vendor/iced-winit/README.cagents.md`,
"Popups that take their toplevel's keys without a grab"; libcosmic's own
popups set it to false (`vendor/libcosmic/PATCH.md`). `popup::Action::TakeKeyboard` starts
the same routing for a popup that was created without it, once the
application has moved the focus its content needs into it.

## Isolated named-state restoration (#8080)

`user_interface::restore_cached_named_states` delegates to
`iced_core::widget::Tree::restore_cached_named_states`, which stops before the
children of nodes marked `Tree::isolated_named`. See
`vendor/iced-core/README.cagents.md`.

## What invalidated a layout (#8946)

`State::Updated` carries where the layout was first invalidated in place of
whether it was, and `State::layout_invalidation` returns it. See
`vendor/iced-core/README.cagents.md`.

## An overlay is drawn with its own layout

Upstream keeps the overlay layout made at the start of `update` and hands it to
whatever overlay the widgets raise when `draw` or `operate` runs. A widget that
raises another one in between without invalidating the layout, as message
actions shown on hover do when the pointer moves to the next message and a
hover card does when it closes, was then walked with a layout of another
shape. The button and container widgets unwrap a child it did not have, which
ended the application. `UserInterface` now keeps only the overlay's pointer
interaction, and `draw` and `operate` lay out the overlay they collect.

`the_actions_the_pointer_moves_to_are_laid_out_as_themselves` in
`crates/cagents-ui-transcript/src/chat_ui/hover.rs` covers both, for a button
and for a container. Remove this when upstream lays out the overlay it draws.

## An overlay is drawn in the frame that raises it

Upstream's `draw` skips overlays unless one was up when an `update` began. A
widget that raises its overlay while it handles `RedrawRequested`, as message
actions do when that frame is the first to find the pointer over the message
or the keyboard in them, then stayed hidden until something else asked for a
frame, which in a window at rest nothing does. `draw` now always asks the
widgets for their overlay, as every `update` already does.

`actions_show_in_the_frame_that_first_finds_them_wanted` in
`crates/cagents-ui-transcript/src/chat_ui/hover.rs` covers it. Remove this when
upstream draws an overlay raised during a redraw.
