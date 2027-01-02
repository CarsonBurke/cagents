# Iced futures: subscription events that are never dropped

Source: `iced/futures` from [pop-os/libcosmic](https://github.com/pop-os/libcosmic/tree/caec74c2559924443f12fc6faf97a5bcefe6271d/iced/futures), revision `caec74c2559924443f12fc6faf97a5bcefe6271d`. Upstream MIT license is included. The manifest is normalized to retain the same pinned dependency graph outside the upstream workspace.

## Every event reaches a listener that falls behind (#3644)

Upstream, the subscription `Tracker` gave each subscription a channel of 100
runtime events, queued with `try_send`, and dropped what did not fit with the
warning `Error sending event to subscription: TrySendError { kind: Full }`. A
listener's stream stops reading while it waits for the runtime to accept its
last message, so when the main thread fell behind, listeners such as
`event::listen_with` lost key presses and window events. Their filters run
only after an event is queued, so an application could not avoid it.

`src/subscription/tracker/queue.rs` replaces that channel with a queue that
never drops an event. It grows while its stream is not reading, which in
practice means while the stream waits for the shell's proxy to free a slot;
it relies on the proxy's slot accounting to resume. A new redraw or cursor
move replaces a queued one of the same kind, window and status if only other
redraws and cursor moves were queued after it, so those stay bounded during a
stall and the backlog grows only with real input such as keys and clicks.
Every listener in cagents and libcosmic needs only the latest redraw and
cursor position. The queue logs when its backlog passes 1024 events and each
time it doubles after that, until it drains. A subscription whose stream
drops its event input still receives nothing, as before.

The vendored `iced_winit` also stops broadcasting the resize request it adds
to every window's batch; see `vendor/iced-winit/README.cagents.md`.

The contract tests are `subscription_events` in `crates/iced-contracts`. Remove
this patch when the pinned upstream tracker stops dropping events.

## Zero-allocation `Tracker::update`

Upstream, `Tracker::update` allocated a fresh `std::collections::HashSet<u64>`
on every update to mark surviving subscription recipe IDs. `src/subscription/tracker.rs`
replaces that per-update set with a monotonically advancing `u64` generation
counter on `Tracker` and `Execution` (resetting marks on `u64::MAX` wraparound),
avoiding heap allocations in the steady state and reducing per-recipe hash
lookups. Covered by `subscription_events::tracker_update_starts_keeps_dedups_and_drops_across_generations`
in `crates/iced-contracts`.
