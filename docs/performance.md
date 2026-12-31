# Performance measurements

- [Redraw scheduling](#redraw-scheduling)
- [Activity spinner cost](#activity-spinner-cost)
- [Idle UI wakeups](#idle-ui-wakeups)
- [Native chat stage attribution](#native-chat-stage-attribution)
- [Pane open](#pane-open)
- [Terminal pipeline](#terminal-pipeline)
- [Terminal search](#terminal-search)
- [Busy terminals and the update tail](#busy-terminals-and-the-update-tail)
- [Many streaming chats](#many-streaming-chats)
- [Workspace model edits](#workspace-model-edits)
- [Native chat viewport](#native-chat-viewport)
- [Memory beside other apps](#memory-beside-other-apps)
- [Idle retained actors](#idle-retained-actors)
- [Idle Codex app-servers](#idle-codex-app-servers)
- [Work board polling](#work-board-polling)
- [Git watcher during builds](#git-watcher-during-builds)
- [Saved Codex transcript pages](#saved-codex-transcript-pages)
- [Saved Claude transcript pages](#saved-claude-transcript-pages)
- [Reference results](#reference-results)

These workloads are opt-in, local, and non-gating. Never compare unoptimized
`dev` or partially optimized `dev-runtime` results with the release baselines
below.

`dev-runtime` optimizes dependencies only: `[profile.dev-runtime.package."*"]`
does not cover the workspace's own crates, so `cagents`, `cagents-ui` and the
other workspace members build unoptimized, and a native measurement of
application code roughly doubles. Build a native measurement with
`CARGO_PROFILE_DEV_RUNTIME_OPT_LEVEL=2`, which `scripts/native-evidence` and
the build gate forward to the build host, and check that Cargo reports
`[optimized + debuginfo]`. A `--ui-trace` summary from an unoptimized
application build ends its first line with `[unoptimized application build]`.
Debug assertions stay on in that build except in
`wgpu-core`; confirm a renderer or allocator cost on a release build before
acting on it.

## Redraw scheduling

```sh
sh scripts/run-redraw-latency /tmp/cagents-redraw-reference
```

The output directory must not already exist. Relative paths are resolved from
the directory where the script is invoked. This `latency-harness` lane builds
the CLI, host, and UI separately in **release** mode, then runs five
fresh UI processes with private HOME and XDG directories. Each run walks eight
synthetic unloaded cards with a fixed seed: 32 warmups and 256 recorded
adjacent focus changes. No user sessions or PTYs are loaded. It requires a
graphical session, `jq`, `timeout`, and the normal native release
prerequisites.

The metric is **requested state committed to first matching-view
RedrawRequested**. It measures redraw scheduling latency, not renderer
submission, compositor presentation, scanout, or arbitrary input-to-visible
latency. The recorder currently samples `card_focus`. The command palette is
available in the application; recording its `palette_open` and `palette_query`
actions is planned. Superseded or unfinished generations settle as abandoned,
never as a successful redraw.

The run emits private raw JSON, median/p95/p99/worst summaries, a
reference-machine manifest, and the strict sample schema
(`fixtures/redraw-scheduling.schema.json`). Reports allowlist revision, dirty
state, fixture and build mode, session and compositor, scale, numeric hardware
facts, and local interaction sequences and durations. They contain no user
paths, titles, URLs, query text, terminal contents, user identifiers, or stable
entity IDs. The disabled recorder is an explicit compile-time no-op: it reads no
clock and allocates nothing. Provisional **50 ms p95 / 100 ms p99** budgets stay
non-gating until a named reference baseline is accepted.

`sh scripts/run-redraw-latency --scroll` runs a separate deterministic,
in-process terminal scroll workload (no compositor, daemon, or release build).
It reports what one viewport scroll command costs, and so what applying one
coalesced move per frame saves over applying every wheel notch.

## Activity spinner cost

A visible activity spinner turns every display frame while the main window is
focused (`SPINNER_ANIMATION` in `crates/cagents-ui-kit/src/ui_controls/gauge.rs`).
It does not redraw the window to do it: on its redraw event it asks for
animation frames, and the window presents its last drawing again, turned by
the renderer's clock, until something else needs the widgets drawn. See
[What a spinner frame costs](#what-a-spinner-frame-costs). An unfocused window
may still be in view, so its spinners keep turning, but slower: one frame
every `SPINNER_BACKGROUND_FRAME` (500 ms), turning the arc thirty degrees,
`SPINNER_BACKGROUND_STEP`. Measure the UI process with one busy agent on
screen:

1. Run `scripts/run-development` without `--debug` in a nested
   session, using the isolated environment from
   [chat-composer-fixture.md](chat-composer-fixture.md). The fixture's first
   turn stays busy, so its channel shows sidebar, tab and footer spinners
   without a real model.
2. Open the busy channel, leave the pointer still, and read `utime + stime`
   from `/proc/<ui-pid>/stat` across a 20 s interval. Also read the main
   thread's `voluntary_ctxt_switches` from `/proc/<ui-pid>/task/<ui-pid>/status`.
3. Repeat with another window focused, then with the agent interrupted for the
   idle floor.

Local reference: Ryzen 7 7840HS, Radeon RX 7600S, `dev-runtime` build, nested
niri 26.04 inside a headless KWin 6.4 virtual output, 1596x929, scale 1.0.
This was measured when the focused cadence was 100 ms, before the frame-cost
changes in the next section. Each row reports 20 s samples, as a percentage
of one core:

| State | Before (`c07b6f78e`) | After |
| --- | --- | --- |
| One busy agent, window focused | 11.1-12.6% (73-86 wakeups/s) | 4.1-4.2% (30-34 wakeups/s) |
| One busy agent, another window focused | 9.1-9.5% (79 wakeups/s) | 1.15-1.25% (5-6 wakeups/s) |
| Agent interrupted, window focused | not measured | 1.6% (7 wakeups/s) |

Two changes produced the focused result. At the 100 ms cadence alone, the UI
still used 11.8% of a core because Iced's event loop kept a deadline that had
already elapsed. After a redraw scheduled a later deadline, the event loop
polled with a zero timeout until that deadline arrived (about 630
`epoll_pwait` calls per second). The vendored `iced-winit` now replaces an
elapsed deadline with the requested one; see `vendor/iced-winit/README.cagents.md`.
Each remaining step still repaints the whole window, which is why a busy
agent still costs about 3% of a core above idle in this build. Slowing
unfocused spinners instead of stopping them costs little: an earlier revision
that stopped them entirely measured 1.0-1.6% with another window focused
(3 wakeups/s).

### What a spinner frame costs

A spinner asks its window for animation frames (`Shell::request_animation`)
and draws itself as an SVG that spins from an instant with a period
(`Svg::spin`). While nothing else has changed since the window last drew its
widgets, iced-winit answers such a frame without updating or drawing the
widget tree (#3581), and iced_wgpu draws only the spinning images, over a
picture it keeps of everything else in the window (#11625). Anything else that
needs a drawing, an event, a rebuild, a layout or a timed redraw, draws the
window as before, and the spinners renew their requests on its redraw event.
The vendored crates' READMEs (`iced-core`, `iced-runtime`, `iced-winit`,
`iced-graphics`, `iced-wgpu`) describe each part.

Measured on fw16 (Ryzen 7 7840HS, load average 23-32 on 16 threads) with
`tests/fixtures/busy-workspace-scene.sh`: thirty chats in ten channels, five of
them streaming, in a 1600x1000 window at scale 1. Both builds are at opt-level
2, and each row is 21 s at 60 frames a second:

| Channel shown | Build | UI main thread | Instructions | GPU | Present p50 |
| --- | --- | --- | --- | --- | --- |
| Its chats rest | `1d37f5d0c0` | 8.2% | 90 M/s | 2.7% | 1.22 ms |
| Its chats rest | with the picture | 4.2% | 13 M/s | 0.8% | 0.51 ms |
| One of its chats streams | `1d37f5d0c0` | 8.2% | 92 M/s | 2.8% | 1.19 ms |
| One of its chats streams | with the picture | 4.7% | 18 M/s | 0.8% | 0.53 ms |

What is left of such a frame is mostly the kernel's and the driver's work for
any frame: acquiring an image, one render pass, submitting and swapping. The
picture takes 4 bytes a pixel, 6.4 MB for this window, for as long as something
turns in it.

Before #3581, every spinner step redrew the whole window: the redraw event and
drawing walked the whole widget tree, and the present prepared every layer.
Two changes had made that cheaper (#3564): iced_wgpu keeps a text group's
prepared glyphs while it draws the same text in the same place (#3571), and a
sidebar row looks for focus only after an event that may move it (#3575).
Even so, a step cost about 3-4 ms of the UI thread, which held the cadence at
50 ms, twenty frames a second.

Workload: fw16 (Ryzen 7 7840HS), nested KWin at 1500x900, scale 1. The
`realistic` seed, with four fixture Claude agents working in one channel, both
chat panes showing long transcripts and the pointer still. Every build is
`dev-runtime` at opt-level 2 with frame pointers; how the application crates
were raised to it is not recorded (see the top of this page). Each row is one run: 30 s of
`/proc` CPU time for the UI's main thread, plus the ranges of the
`CAGENTS_UI_TRACE` frame lines (5 s windows) from the same run. fw16 was
shared and loaded (load average 13-21 on 16 threads), so compare rows taken
back to back rather than with older tables:

| Build | Window | Frames | UI main thread | Frame work p50 | Frame work p95 | Interval p95 |
| --- | --- | --- | --- | --- | --- | --- |
| `baad545db`, 50 ms steps | focused | 20/s | 8.5% | 3.0-3.5 ms | 5.9-17 ms | 51-55 ms |
| animation frames only | focused | 60/s | 9.6% | 1.1-1.3 ms | 1.9-3.3 ms | 18-20 ms |
| animation frames and retained layers | focused | 60/s | 7.3% | 0.71-0.81 ms | 0.8-1.9 ms | 17.5-19 ms |
| `baad545db` | another window focused | 2/s | 1.9% | 5-13 ms | 15-16 ms | 501 ms |
| animation frames and retained layers | another window focused | 2/s | 1.7% | 2.6-3.1 ms | 16-25 ms | 509-518 ms |

So spinners turn three times as often for less of the UI thread than before.
The frames are paced by the compositor's frame callbacks (16.7 ms at 60 Hz).
Frame work p99 stays at 12-16 ms because of the full draws in the window,
about one or two a second from the chat's clock and the agents' output,
which cost what they did before. A spinner-only frame still cost about
0.7 ms, most of it encoding a render pass over every layer of the window,
which the picture of the window now saves. An unfocused
window keeps its 500 ms cadence; with the window hidden behind another one,
the compositor sends no frame callbacks and the app drew once a second at
1.5% of a core.

The software renderer (iced_tiny_skia) is not vendored and ignores
`Svg::spin`, so under it a spinner turns only when the window draws its
widgets, while the window still asks for a frame every display refresh. An
accessible window finds its focused widget, an operation, before it draws,
so it can still present between draws.

## Idle UI wakeups

A focused text cursor blinks for ten seconds after the last input, then rests
visible and asks for no more frames, following GTK's
`gtk-cursor-blink-timeout`. Every cursor shares that schedule:
`iced_core::text::Blink` in `vendor/iced-core`, used by iced's text editor and
text input (`vendor/iced-widget`), libcosmic's text input, the app's code editor
and the terminal. Before, each focused cursor repainted the whole window every
500 ms for as long as it held focus, and the chat composer holds focus after a
chat opens or a message is sent.

Where the desktop states its own blink through the settings portal
(`org.gnome.desktop.interface` on GNOME, GTK and COSMIC), cursors use its
interval and timeout instead, and follow changes while the app runs. With
blinking turned off, every cursor is steady and asks for no frames, including a
terminal whose program requested a blinking cursor.

To measure it, seed a fixture with 30 settled chats, start a session with
`scripts/native-evidence start SIDE --ui-trace`, spawn three agents whose
first turn stays busy, then interrupt them. Leave the composer focused and the
pointer still. Sample each UI thread's `voluntary_ctxt_switches` and
`schedstat` CPU time from `/proc/PID/task/*` over 60 s, 30 s after spawning
and 20 s after interrupting. The `ui-trace` summaries give the redraw count and
time per five-second window.

Local reference: fw16 (Ryzen 7 7840HS), `dev-runtime` build, headless nested
session at 1500x900. Before is `374370965`; after is `2aec4b05c`. CPU is a
percentage of one core:

| State | Before | After |
| --- | --- | --- |
| Agents settled, composer focused: UI thread | 7.0 wakeups/s, 2.0% | 1.7 wakeups/s, 1.1% |
| Agents settled, composer focused: redraws | 2.7/s | 0.8/s |
| Agents settled, composer focused: clipboard thread | 6.2 wakeups/s | 2.2 wakeups/s |
| Three agents working: UI thread | 26.4 wakeups/s, 6.1% | 23.5 wakeups/s, 5.5% |

The after build also has the wgpu-core change below, which makes every frame
cheaper, so the CPU columns credit both changes. The wakeups and redraws are
the cursor's alone. With agents working, the spinners then asked for ten
frames a second, so the cursor's frames made little difference there. Neither side logged a UI-thread
call over 50 ms after startup. The remaining settled redraws follow the app's
own updates.

`dev-runtime` builds also turn off wgpu-core's debug assertions. With them,
WGPU captured a backtrace whenever it took its snatch lock, on every frame, and
the runner's `RUST_BACKTRACE=1` made that a real stack walk: about 16% of the
UI thread's profile samples with three agents working. Release builds never
paid it. The CPU difference in the working row is within the noise of the
shared build host.

## UI thread trace

Development UI builds started with `CAGENTS_UI_TRACE` set log, every five
seconds, how much wall time the UI thread spent in `update` (by the message's
outer two variant names, such as `ChatUi(Stream`), `view`, `subscription`, and
the window content's layout, draw, event handling (by event kind), tree diff,
widget operations, accessibility tree and overlay collection. Beneath each
total, the sidebar's and the workspace's shares are broken out, and within
the workspace each pane's share by kind, such as `pane chat` or
`pane terminal`. `view` is also split into `sidebar`, `workspace`, `chrome`
and `bars and overlays`, and `subscription` into the application's domain
subscriptions, such as `chat` or `conversation pull request`. Each call that
takes 50 ms or more is logged as it returns, as `ui-trace slow PHASE LABEL MS`.
A frame that took the thread 100 ms or more is logged as `ui-trace frame MS in MS cpu MS queued MS`
with each phase's share and how many calls it was, since several shorter calls can
fill one frame. It counts all that was done since the previous frame, so a window
that handles events without drawing can log one though nothing blocked that long:
`in` is the time since that frame. `queued` is time the thread could have run but
other threads had the processors, which only Linux tells; the rest beyond `cpu` it
waited, for a lock, the display or the disk, whose page faults are counted.
A nested `update` counts toward the outermost one. The `dispatch` lines show
each forwarded handler's inclusive share of that time. Overlays' own layout and
drawing, the libcosmic chrome around the application view, and the renderer's
presentation run outside the measured root, so the thread's CPU time exceeds
the traced total.
The `Projection` phase breaks out the share of `update` spent on its
projection tail, without adding to any total. A label such as
`Full Sidebar(OpenChannel` or `Unchanged ChatUi(Wake` names the projection an
update took and its message; `Camera` is the full projection's panning path,
and `Postlude` the work every update ends with. `stage chrome`,
`stage sidebar_channels` and the other `stage` labels time the tail's stages
across all updates.
Each five-second report also covers the frames the shell presented, on any of
its surfaces: how many, the p50/p95/p99/max **work** of each, and the same
quantiles of the **interval** between consecutive presentations, as
`ui-trace   Frames n=N work ...` and `ui-trace   Frames interval ...`. A
frame's work is the wall time the shell spent handling events since it
presented the previous frame, up to presenting this one: the updates, view,
layout, drawing and presentation it took, but not time spent waiting for
events, nor winit's own dispatch outside the shell's event handler. The first
frame also carries startup, including creating the compositor. The interval
shows pacing against the display's refresh only while the UI draws
continuously, as during streaming or an animation: the shell draws on demand,
so the first frame after an idle stretch reports that stretch as its interval.
Popups, menus and tooltips are surfaces of their own, so presenting one beside
the main window adds a short interval and splits the work between the two. A
window with no frames and no other traced work prints nothing, so an idle UI
that draws nothing stays silent. The shell reports frames through
`iced_runtime::frame`, a hook in the vendored runtime; see
`vendor/iced-winit/README.cagents.md`.
Beneath the frame lines, `ui-trace   Present STAGE n=N ...` gives the same
quantiles for presenting each frame: `total` wall time, the UI thread's `cpu`
time over it, and its stages, `acquire` (waiting for a surface image),
`prepare` (uploading layer data), `render` (recording the render pass, which
wgpu only queues), `trim` (releasing caches and atlas space the frame no
longer uses, on a full draw), `finish` (wgpu validating and encoding the queued passes
into a command buffer), `submit` (handing it to the GPU queue) and `swap`
(handing the image back), and `Present layers` how many layers each frame
drew, or how many pieces of them where a spinner turns over a picture of the
rest. Where `cpu` falls short of `total`, the thread was blocked, as on the
GPU or the compositor, or preempted on a loaded host; see
`vendor/iced-graphics/README.cagents.md`.
`ui-trace latency key press queued MS` measures from winit delivering a key
press to the shell until the first frame presented after the shell dispatches
the key's input batch. It includes the time spent waiting in the shell's queue.
`ui-trace latency key press MS` measures from when the key reaches the
window's traced widget tree until the next presentation. Both omit repeats.
The queued line covers winit key presses, including ones handled by an overlay
before reaching the traced widgets. Read both for keys that type or move.
A key that changes nothing visible still reports the wait for the next frame
on any surface.
`ui-trace keys missed a frame N` counts key presses that had arrived when a
frame was drawn without them, because the shell hands input to the widgets after
the frame. Such a key waits one more display refresh. Frames on any surface
count, so with a popup or a second window open this is an upper bound.
`ui-trace startup STEP MS` gives how long the process had been running at each
step of a launch: the window lease, the daemon's answer, the saved workspace,
the application's start, its window, its first frame and the first in which
nothing in view is still loading, and once for every conversation that
connects. `fonts read` comes from a thread beside these: the first text to be
shaped waits for it. The first launch of a native evidence session also counts
the harness's wait before the executable replaces it, so compare later launches.
`ui-trace latency first conversations shown MS`, `channel shown MS` and
`comparison shown MS` run from asking for a view to the first frame where
nothing in the visible panes is still loading; opening another view first
starts the time over. A chat has loaded once its messages can be read, even if
they come from its saved history and its agent is still connecting. A launch
also waits for the panes themselves, which a window on another device has to
ask for. Beneath each of the three, `ui-trace   +MS STEP ...` lines list what
the UI thread did meanwhile, in the order it began: the updates with the
projection each ran, the tree diffs, layouts and other phases, and a `frame`
line, with its work, for every frame presented. Calls of one name in a row
share a line. Read it for what a view waited for, which the five-second totals
can't tell.
`palette shown MS` runs to the palette's first frame.
`changes shown MS` runs from choosing a worktree whose Changes the window
doesn't hold to the first frame that lists them, and `file shown MS` from
choosing a file in a panel to the first frame with its text. Neither starts
another over. In a window on another device, `ui-trace device connection N`
counts each connection the window opens to it: the lines between two latencies
say how many a step needed. To compare two revisions over a slow link, set
[the fixture device's delay](fixtures.md#a-device), take the same steps
with `--ui-trace`, and read the lines of both logs; run once without the delay
too, to see that nothing got slower nearby. `scripts/device-traffic` says what
those connections were for.
`scripts/native-evidence start SIDE --ui-trace` sets the variable for a session;
the lines go to its `logs/ui-SIDE.log`. With the variable set, one thread writes
these and the ordinary debug lines, so no timed step includes waiting for a busy
disk to take a line. Lines still queued when the process ends are lost, and a
panic's report, which doesn't wait for them, can come before lines logged
earlier. Without it a scope reads one flag, the UI thread writes its own debug
lines, and other builds compile the trace out.

Use it to tell which work keeps the UI thread busy when the app stalls. Pair it
with `/proc/PID/task/PID/syscall` sampling to see whether the thread is ever
blocked rather than busy: a thread in `epoll_pwait` is idle, while `futex`,
`read` or `wait4` on the UI thread is a stall that no amount of view caching
fixes.

On fw16 the native session's compositor, and so the window, draws on the laptop's
second graphics card, which powers down after five seconds without work. The
first frame after such a rest waits about half a second in `ioctl` for it to
wake. A window on a real screen draws on the card that drives the screen, so
don't count that wait against the application.

## Native chat stage attribution

Development UI builds can record bounded, content-free **inclusive wall time**
for selected chat stages. Set `CAGENTS_CHAT_STAGE_OUTPUT` before startup to a
fresh absolute filename in an existing directory owned by the effective user
with mode `0700`. Use a dedicated private fixture and the normal development
runner; the variable does not grant a build or native testing slot. The runner
selects the `development` feature explicitly, including in `dev-runtime`;
`debug_assertions` does not control this recorder. Ordinary builds ignore the
variable and compile the recording path out. Development builds with the variable
unset keep an inert hot path with no clock read or allocation.

Startup reads the setting once and retains the private parent directory FD.
Normal application close writes an exclusive `0600` file relative to that FD,
without replacing an existing file or following a leaf symlink. A later rename
of the parent does not redirect output to a replacement directory. Output is
not written from `Drop`, per frame, or by a timer. A failed or abnormal close
can leave no report or a partial report; do not interpret it as zero work.

Schema `1`, clock `1` means Linux `CLOCK_MONOTONIC` nanoseconds. The report has
fixed stage indices, numeric counts and timing fields; it contains no chat text,
paths, entity IDs or event payloads:

| Index | Stage | Measured caller |
| --- | --- | --- |
| 0 | Refresh | `Runtime::refresh`, including its early returns |
| 1 | Parent preparation | Parent `prepare_transcript_cache` in refresh |
| 2 | Child preparation | `prepare_child_cache`, including empty selection |
| 3 | Parse | Markdown source advance and content append/restart |
| 4 | Highlight | Fence scan and syntax-block update |
| 5 | Turn build | Actual `turn_part_view` construction of one row of an exchange, including retained cache misses |
| 6 | Shape | Cold selectable-prose `ParagraphBuffer::with_spans` |
| 7 | Retained clone | Cached layout `Node::clone` on a retained layout hit |

These hooks cover named synchronous stages, not every text renderer, widget
layout, event, GPU operation or application task. A quiet cache hit can have no
turn construction or shaping calls. Missing stage time is not evidence that the
remaining work costs nothing.

The recorder retains at most 1024 one-second buckets relative to
`origin_monotonic_ns`. Elapsed spans are split by overlap across bucket
boundaries, with a loop bounded by that capacity. Started and ended endpoints
belong to their own half-open buckets. `crossing_calls` marks a span touching a
bucket without being wholly contained in it; an endpoint at the right boundary
belongs to the next bucket. Per-bucket maxima describe overlap in that bucket;
summary maxima describe whole calls. Summary counts, wall time, clock failures
and outside-horizon values saturate. Unmatched endpoints or failed clocks must
remain visible in analysis.

Join complete bucket ranges to the fixture's actual emission timestamps and
the sampler's actual read timestamps. Do not assign an entire cross-boundary
span to its finishing bucket. Nested stages overlap: refresh includes parsing
and highlighting. Their totals are not exclusive
time and cannot be summed into CPU utilization. Wall time includes scheduler
delay; these are not on-CPU stacks, input latency or presentation timestamps.

Before claiming a CPU improvement, compare fresh identical-corpus cases using
the same optimized instrumentable binary with the variable unset and set.
Keep source, provider rate, selected scope, focus preparation, observer actions
and process identity receipts fixed. Record sampler overhead and ambient
pressure; repeat controls separately when needed to measure variance. Source
tests and headless `frame_cost::measurements` workloads do not replace native
measurements, selection/Copy/accessibility validation, or complete history
preservation.

The focused recorder tests live in `cagents-ui-transcript`; include
`development` for output-custody tests:

```sh
cargo test --locked --no-default-features -p cagents-ui-transcript --features development --lib chat_stage::recording::tests
```

Run builds and tests only through the repository's serialized admission process.
This command is a test reference, not an automatic workload or a current
performance qualification.

## Pane open

```sh
RUST_LOG=cagents::pane_open=trace scripts/run-development --debug --log-file /var/tmp/cagents-pane-open.log
```

The `cagents::pane_open` target timestamps one pane's way onto the screen in
the explicitly captured local debug log, keyed by card: `requested` when the card is created,
`start_dispatched` when its terminal start is handed to the daemon,
`recovered`, `daemon_ready` and `attached` on the blocking start, `started`
when the UI holds the terminal surface, and `visibility` for each change of
mounting class.
`wake` (trace level) marks every terminal frame the UI drains, so the first one
after `started` is the first content and the last one is the settled prompt.

For a plain terminal, start native evidence with
`--daemon-trace cagents::pane_open=trace,warn` and join the UI and daemon logs
on the terminal ID. `recovered` to `daemon_ready` covers the readiness check.
From there to `spawn_received` covers the worker connection and the daemon's
request gates. The Spawn handler logs `spawn_received` after those gates.
From there to `worker_admitted` covers the reservation, authority registration
and entry into the PTY worker.
`holder_start` to `holder_ready` covers holder creation, scope enrollment on
Linux and the PTY handoff. From `holder_ready` to `spawn_reply_ready` covers
worker activation, publication and reply preparation. From there to
`attached` covers delivery and the UI attachment waiter.

A new pane mounts in the update that creates it, at its final width, and is
revealed through its animating slot; nothing waits for the layout transition.
Local reference on a Ryzen 7 7840HS under a headless niri with software
rendering, `dev-runtime` build, 16 terminal opens per side in a project
worktree, alternating baseline and change:

| Milestone | Before | After |
| --- | --- | --- |
| Pane contents mounted | 249–340 ms | 2–4 ms |
| Terminal surface in the UI | 46–124 ms | 54–85 ms |
| First terminal frame the UI drains | 49–135 ms, into an unmounted pane | 57–89 ms |
| Last frame of the opening prompt | 397–549 ms | 100–231 ms |

These are scheduling timestamps from one process, not presentation times.

## Terminal pipeline

The daemon delivers live and completed terminals' semantic events on one shared
`terminal-event-notify` thread. Registering a terminal replays its startup events
before later metadata and completion events; callbacks never run under the
publishing worker's locks. This removes the per-terminal `cagentsd-events-*`
monitor. Holder-control reports also use one `terminal-io` reactor thread.
Each watcher retains its authenticated original socket and root pidfd; a partial
frame or idle holder cannot block other watchers. Reads use per-call
`MSG_DONTWAIT`, preserving the control writer's blocking descriptor flags.
PTY parsing, PTY readers, and UI socket transport still have separate thread
costs; these changes alone do not meet a total idle-plus-one-thread-per-terminal
budget.

For multi-terminal memory comparisons, report daemon and UI RSS separately
and use PSS for holder processes: their executable mappings are shared, so
summing holder RSS counts those shared pages repeatedly. Record thread counts
alongside RSS/PSS and input p99 on the same workload and build profile.

```sh
scripts/benchmark-terminal all
# Use only a dedicated test daemon: the fixture creates terminal descriptors.
scripts/benchmark-terminal all --socket /absolute/private/runtime/cagentsd.sock
RUST_LOG=cagents::terminal_pipeline=trace scripts/benchmark-terminal input
```

`scripts/benchmark-terminal` runs the `terminal-workload` example in release
mode with the `host` feature. The workloads cover idle, burst, short-line,
sustained, full-screen ANSI, large/resized, and four-terminal output, plus
single- and multi-terminal input probes. Default mode uses real PTYs in process;
`--socket` uses the matched daemon and the production hosted IPC connection.
Both drive synthetic 60 Hz snapshot acknowledgements. Daemon mode retains exited
descriptors, so never point it at a personal or production daemon.
The script resolves relative socket and trace paths from the calling directory.

Budgets:

- Input to snapshot: **50 ms p95 / 100 ms p99**. JSON records the measured
  percentiles and whether they pass. This is not an input-to-present claim.
- Throughput (initial, non-gating): **50 MiB/s aggregate** for conventional
  sustained single- and four-terminal output, and **5 seconds** for the 32 MiB
  pathological short-line workload. JSON includes emitted bytes, throughput,
  and pass/fail; process startup and final-state observation are included in
  wall time.

How the pipeline stays cheap: snapshot capture consumes generation-matched draw
credit rather than capturing every PTY batch. Parsing and semantic events
continue without credit, dirty state is retained, and EOF publishes final
contents. Idle terminals do not request a continuous redraw loop. Long-lived
hosted and daemon IPC connections reuse frame buffers.

### Idle scrollback memory

The worker starts incremental Ghostty compression after two seconds of quiet
scrollback activity. It spaces pending steps by 25 ms and clears the deadline
when the pass is complete. Hibernation still runs a full compression pass.

On fw16, a `dev-runtime` session without the browser host loaded the same 15,996-line colorized
Git diff into each of 20 interactive shells, then waited 12 seconds after all
shells finished writing. The `714eb64d3` baseline and `77fc43cd7` candidate used
the same UI and CLI executables with the same viewport and fixture. The daemon
measurements came from `/proc/PID/smaps_rollup`.

| Daemon measurement | Before | With idle compression |
| --- | ---: | ---: |
| Empty RSS | 70.4 MiB | 70.4 MiB |
| Empty anonymous PSS | 11.9 MiB | 12.0 MiB |
| Loaded RSS | 320.0 MiB | 128.3 MiB |
| Loaded anonymous PSS | 254.6 MiB | 63.7 MiB |
| Loaded threads | 90 | 90 |

In a visible pane, Shift+Home reached the retained history and Shift+End
restored the final marker after narrowing the terminal from 103 to 47 columns.
On the candidate, daemon RSS one second after resize was 136.5 MiB, up from
129.6 MiB immediately before it. The candidate daemon's peak RSS over the whole
run was 189.3 MiB, including scrollback loading and resize.

### Pipeline tracing

Opt-in `cagents::terminal_pipeline=trace` records parse/capture, encode/decode,
UI apply, and draw stages where exercised; tracing overhead is excluded from
release throughput claims. The daemon also records `redraw_host_lock`: how long
each redraw broadcast that queued a frame held the host lock, summed over its
holds. It does not include time spent waiting for the lock. The daemon prints
these stages only with `CAGENTS_LOCAL_DEBUG=1` and `RUST_LOG` set. Summarize a
collected log with:

```sh
target/release/examples/terminal-workload --summarize-trace /path/to/trace
```

Missing stages are reported, not estimated. Physical scanout remains
unmeasured.

`terminal-workload --emit visual-input` runs only the output generator, for use
inside the native UI: it accepts `r`, `g`, and `b` to repaint with distinct RGB
colors, and `q` exits.

## Terminal search

```sh
cargo test --release --locked --no-default-features -p cagents-terminal-host --lib \
  benchmark_ -- --ignored --nocapture --test-threads=1
```

These opt-in owner-thread workloads print five raw durations and their median.
Matcher-only cases cover ASCII misses, dense case-insensitive hits, a long
repetitive wrapped prefix without a match, Unicode case folding, Unicode
misses, and partial case-fold expansion misses. The live
case includes Ghostty formatting and cell lookup; the completed-history case
uses the production 8 MiB archive budget. Terminal/history setup is outside
timing, and each timed sample includes result creation and disposal. They do
not measure UI latency or compositor presentation.

Misses and hits both scan all retained rows. Past 10,000 matches the newest are
kept and the results carry the truncation flag.
Both live and completed cases print their actual retained row counts and assert
minimum fixture sizes and expected results. Compare each workload against its
own baseline, since the archive budget can retain fewer rows than live history.

The matcher uses substring search to skip nonmatching spans while preserving
whole-source-character boundaries for Unicode case-fold expansions and greedy
non-overlapping matches. Live ASCII formatter rows append and lowercase in
bulk. Unicode cells retain their emulator-derived column mapping; completed
rows preserve their gaps and cell widths. Boundary checks precede substring
search so impossible expansion candidates do not repeatedly rebuild its searcher.

Local reference on a Ryzen 9 9900X, release mode, against `9772b55`: three
alternating baseline/optimized rounds with five samples each, pinned to CPU 23.
These are pooled medians on a shared host, not performance budgets. The fixture
retained 7,132 live rows and 6,317 completed rows. Raw samples and build facts
are in [terminal-search-reference.json](../fixtures/terminal-search-reference.json).

These capped-hit samples predate keeping the newest matches: their scans
stopped at the 10,001st, so today's take longer.

| Workload | Before | After | Speedup |
| --- | --- | --- | --- |
| Live history, miss | 11.49 ms | 4.26 ms | 2.70× |
| Live history, capped hits | 8.13 ms | 3.15 ms | 2.58× |
| Completed history, miss | 14.60 ms | 3.81 ms | 3.83× |
| Completed history, capped hits | 11.28 ms | 2.86 ms | 3.95× |
| Matcher ASCII, miss | 91.41 ms | 5.31 ms | 17.21× |
| Matcher ASCII, capped hits | 5.72 ms | 0.45 ms | 12.66× |
| Matcher wrapped repetitive prefix, miss | 652.23 ms | 47.30 ms | 13.79× |
| Matcher Unicode, capped hits | 4.05 ms | 1.89 ms | 2.14× |

Matcher misses process 40,000 rows; in these samples matcher dense hits processed
about 2,501 rows before reaching the result limit, and each live/completed
capped-hit workload about 5,001 rows. The baseline uses the original matcher and live
ASCII ingestion with the same benchmark fixtures; its bulk-append benchmark
helper delegates to the original character-by-character implementation.
The two additional Unicode-miss guard workloads have optimized samples only
in this reference; no before/after claim is made for those cases.

## Busy terminals and the update tail

After most messages, `Cagents::update` runs a tail of whole-workspace
projection: sidebar channels and worktree panes, worktree protections,
selection, source control, transcript probes and chrome. Terminal wakes that
change no metadata, and repaint-only ticks (`ChatUi` ticks and
browser progress ticks), now skip it. A wake whose only
change is a reported terminal title (OSC 0/2) runs only chrome, which includes
the window title. Reported titles on their own cause at most one save, and
one publication to shared views, every three seconds. The unit tests in `crates/cagents-ui/src/app/terminal_output_tests.rs`
count the tail passes, chrome syncs and saves each message causes.

The full projection is the default. An update projects less only where the
handler for its message declares what it changed, by returning a narrower
`Projection` beside its task, so a new handler is correct before it is fast.
A handler that returns before the projection makes the same claim. Typing is
the busiest case: a key that a text field took, a key release and a
modifier change answer nothing in the workspace and project nothing, and the
pointer crossing the tab strip changes only which tab is drawn hovered. A key
that does something, such as Ctrl+Tab moving the focus or Escape closing a
dialog, projects everything in its own update rather than leaving the
projection to whatever message comes next.

`app/projection_oracle.rs` checks each narrower declaration. After an update
whose projection was narrower than `Full`, it runs the full projection and
compares what the workspace derives: the sidebar model and state, card chrome
and indices, terminal ordinals, pane and window titles, inspectors, transcript
probes, worktree owners and protections, the panes whose working directory
and find bar are kept, and which source control, branch comparison and
history reads are current. It does not compare the tasks the projection
returns. Every unit test built with debug assertions runs it and fails,
naming the message and the stale part. Before an outermost update whose
message can project narrowly it first brings that state up to date, because
tests often arrange state directly and leave its projection to the next
update. An update whose handler returned before projecting is checked when
it returns if its state was brought up to date first. Otherwise the next
update that brings the state up to date reports what it found stale against
that earlier update, rather than repairing it silently; stale state found
after an update that did project is put down to a test's own arrangement.

Set `CAGENTS_PROJECTION_ORACLE` for a development build to run the same
check natively. It logs to the `cagents::projection_oracle` target, both a
stale declaration and state found stale before an update, with the update
before it. Each check keeps what its full projection repaired and runs the
tasks it returned, so such a session behaves as though every update
projected everything: it cannot show a stale title or sidebar, and only its
log shows whether a declaration was wrong. It also logs what the full
projection of every other update changed, which finds the messages that
project everything for nothing. The check adds full projections
to narrower updates, so the timing tests turn it off and native measurements
run without the variable.

The workload for these declarations is the `realistic` native evidence seed
(18 projects, 76 channels, 1769 cards) at 1600x1000 under `--ui-trace`, with
three fixture Claude agents streaming long replies, one shown. The run
records idle streaming for 15 s, then types four 77-character sentences into
the shown conversation's composer with `drive type`. It then hovers 14
sidebar rows and 4 tabs twice, scrolls the sidebar, and switches channels 8
times. One run per side on fw16 (`dev-runtime`) compares `a831f307a`, which
traces the stages and projects everything for every key, with the change for
issue #2954:

| Phase | Before | After |
| --- | --- | --- |
| Typing, full projections | 336 `KeyEvent`, 2304 ms | none from keys (2 `RefreshUi` ticks) |
| Typing, worst window's frame work p95 / p99 | 557 / 877 ms | 24 / 57 ms |
| Typing, busy per second of trace | 643 ms | 302 ms |
| Hover, `ChromeUi(HoverTab)` updates | 16, 165 ms | 12, 1.6 ms |
| Whole run, traced busy time | 30.5 s over 146 s | 15.7 s over 136 s |

Before, about two thirds of each key's projection was `stage chrome`, which
rebuilds every card's chrome. A visible streaming conversation's
`ChatUi(Wake)` costs about 2 ms of update each, outside the projection, and is
the largest remaining cost while typing.

The native workload has no script. In the development runner,
inside a nested niri session with fresh private HOME and XDG directories, open
20 terminals with Ctrl+Shift+T. Then use `cagents terminal write` to start one
of these in every terminal:

- Title churn: `bash -c 'i=0; while :; do printf "\033]0;build step %d\007" $((i++)); sleep 0.1; done'`
  (20 terminals, 10 titles per second each).
- Streaming: `bash -c 'while :; do yes cagents-N | head -c 200M; done'`.

After five seconds, sample `utime+stime` from `/proc/<ui>/task/<ui>/stat`
(UI main thread), `/proc/<ui>/stat` (UI process) and the matched `cagentsd`
over 20-second windows.

Local reference on a Ryzen 7 7840HS, `dev-runtime`, `c07b6f78e` (before)
against the #1103 branch (after). Each build had one fresh run with two
windows per workload. The host was shared with other builds, with a load
average of 35 to 45, so treat the differences as indicative only.

| Workload | Main thread before | Main thread after | Daemon before | Daemon after |
| --- | --- | --- | --- | --- |
| Idle, 20 terminals | 0.4% | 0.2% | 0.1% | 0.2% |
| Title churn | 83.7%, 80.9% | 53.7%, 53.2% | 43.7%, 42.8% | 34.6%, 33.4% |
| Streaming | 15.5%, 14.8% | 17.4%, 14.8% | 423%, 420% | 443%, 418% |

Streaming output already took the metadata-unchanged fast path before this
change, so it is unchanged. Its main-thread profile is terminal widget
resolution, layout, accessibility projection and allocation. After the change,
the remaining title-churn time is mostly the same view, layout and render work
that each title causes; `sync_chrome` is about 0.2% of samples.

## Keys that reach update

Every message to `update` rebuilds every window's view, whatever the message
did. Most keys are taken by a focused text field, and a field's own message
already rebuilds for the edit, so the window's `KeyEvent` for the same key,
and for its release, rebuilt it twice more for nothing. `app/key_filter.rs`
leaves such keys in the subscription's filter, before they become messages.
A key a widget took is still delivered when it has Ctrl, Alt or Super held,
when it isn't a typing key (Escape, Tab, Enter and the function keys always
arrive), and while `Cagents::key_interest` says something answers captured
keys: a dialog, palette, chrome popup, browser menu or workspace preview, a
chat picker that owns the keyboard, or the hovered pane that a key would
focus. Releases arrive for modifiers, while one of those holds the keyboard,
and while dictation holds its key. Modifier changes always arrive. `update` publishes that interest after each message; until the
UI has handled a key the filter let through, the filter lets every key
through, so a key that opens a popup cannot leave the next one to a stale
interest. A key that opens one and a key it should answer, in the same batch
of window events, can still be decided on the interest before either.

`CAGENTS_PROJECTION_ORACLE` checks the filter as well. The filter then lets
every key through, and each key it would have left out must answer nothing:
no task, a projection of `Unchanged`, and no change to hover focus,
modifiers, tab history, dictation or the escape answer. A key that did
something fails the unit test that sent it, or natively logs to the
`cagents::key_filter` target.

The workload is the `realistic` seed at 1600x1000 under `--ui-trace` on fw16
(`dev-runtime`), comparing `7930c11cb` with the change for issue #7163. A
quiet phase types 91 keys at 100 ms intervals with `wtype -d 100` into a
finished conversation's composer while nothing streams. Then three fixture
Claude agents stream long replies (about 800 characters a second each), one
shown, and the run types 242 keys at 100 ms intervals, 127 at 40 ms and four
77-key sentences at the harness's 4 ms. Key latency is `ui-trace latency key
press`, from the window's key handling to the next presented frame. Each
column is one run; the streaming runs were repeated with the sides' order
swapped.

| Quiet typing, 91 keys | Before | After |
| --- | --- | --- |
| `KeyEvent` updates | 184 | 3 |
| Views rebuilt per second | 14.8 | 7.3 |
| Key latency p50 / p95 / max | 20.8 / 54.4 / 73.0 ms | 18.5 / 29.3 / 39.3 ms |

| Streaming, one shown | Before | After |
| --- | --- | --- |
| `KeyEvent` updates, 242 keys at 100 ms | 522, 532 | 10, 3 |
| Key latency p50 / p95, 100 ms | 24.3 / 79.3, 36.7 / 52.2 ms | 35.8 / 57.0, 32.6 / 54.5 ms |
| Key latency p50 / p95, 40 ms | 116.5 / 224.9, 25.9 / 45.1 ms | 37.4 / 74.3, 65.8 / 504.3 ms |
| Key latency p95, 4 ms | 441.2, 359.0 ms | 827.5, 533.8 ms |

While a conversation streams, its `ChatUi(Wake)` messages rebuild the view
about 33 times a second, and the UI thread is about 80% busy, with frame work
around 30 to 40 ms. A key's rebuilds join the ones streaming causes, so
removing them changes key latency less than the run-to-run spread. At 4 ms
a key, faster than any typist, the UI can't keep up either way: each key
event costs about 2.5 ms of widget event handling, about 2 ms of it in the
sidebar, and no frame is presented until the backlog drains. Without the
`KeyEvent` messages those stretches are longer, as in all three runs (#7248).

For #7248, a sidebar row that finds its own focus, and has no focus, hover,
menu or drag, returns early for key presses and releases that don't move
focus. That cut each key event's widget cost about five times, from 2.2–3.8
ms to 0.4–0.9 ms. Focus-moving keys still reach every row, because a
focus-following tooltip watches for them while it has no focus. Modifier
changes still reach every row too, since clicks use them.

#7294 also tried holding a backlog of input until a frame had shown the part
already handled, about 8 ms of it at a time. The figures here come from a
build whose key latency also counts the time a held key waited, so they
aren't comparable with the table above. For a 4 ms-a-key burst while a chat
streamed, p95 was 436 and 241 ms with the hold, and 462 ms with its budget
sized to the frame time, against 213, 321 and 259 ms without it. The runs
overlap, but the hold didn't help on balance, and no hold ever happened at
typing speed. A streaming window's events cost about 0.9 ms each, so such a
burst needs more time than the UI thread has, however its events are
ordered. The event loop handles a window's input in one go again (#7293).

## Many streaming chats

`tests/fixtures/streaming-chats-scene.sh` measures the window while eight
agents answer at once, three of them side by side in one channel. No single
step is slow then; the window falls behind through the number of small ones, so
the scene reports how often frames are presented and what share of the UI
thread is used, besides the longest steps. Its header has the commands. Each
chat opens on a long finished history, then streams messages at a live
provider's rate with commands between them, for about ten minutes. The scene
watches the three, switches channels, watches one, scrolls a long transcript,
reads back in it, and types into a composer, each for at least 20 seconds, with
input that a script paces, so compare two sides at a similar host load.

`streaming-chats-scene/summary.py` prints each step's figures from the UI log.
The UI thread's CPU comes from `/proc/PID/task/PID/schedstat` and includes
presentation, which the traced phases leave out: working spinners present about
60 frames a second without redrawing a widget, so frames a second alone says
little about how much is being rebuilt.

A native session says a screen reader is running, so that its driver can find
controls by name, and the window then builds its accessibility tree on every
frame that draws. That was about a third of the traced time here, and a window
without a screen reader spends none of it. The scene turns it off for every step
but switching, which finds channels by name; do the same in another scene before
ranking costs by its `A11y` and `Operate` phases.

## The window's budget

`mise run budget:ui` runs the whole application headless in a large workspace,
with twenty chats at work and three of them side by side, and does what a
person does there: opens and switches between long chats, types, scrolls, moves
the pointer, looks for an old chat in the resume picker and lets agents go on.
It counts the instructions the window's thread retires, which a loaded machine
does not change, and prints for each scene the whole cost and the longest
single update or frame, in millions. It fails when either is over the budget
recorded in `crates/cagents-ui/src/app/channel_open_workload/budget.rs`, so one
build of the branch gives the answer.

Run it for a change to an update, a view, layout, drawing or the workspace
projection. It leaves out what the application hands to workers, what an update
returns to be done after it, such as moving the keyboard focus, presenting to
the compositor, and any wait for a lock or the disk, so a native session still
has to show how the window feels. It needs a Linux hardware counter, which the
build host has and most virtual machines don't.

## Launching and opening in a busy workspace

`tests/fixtures/busy-workspace-scene.sh` times what a person waits for in a
long lived workspace: the `realistic` seed, plus thirty Claude chats in five
projects, five of them long and five still streaming. It relaunches the window,
goes between the long chats, opens the command palette and a comparison of a
6,000-line file, counts what the daemon does with its chats at rest, and
samples the memory of both processes while the window goes from channel to
channel. Its header has the commands, and
`busy-workspace-scene/summary.py` prints the figures. Build both sides
optimized, as above: a launch is mostly application code.

## Workspace model edits

A pane edit in one window reaches every other window as a model edge. The
window applies the edge's effects to its copy and, for a settled presentation
change such as a pane title, projects only that scope. Two trace targets show
where that work goes; with both disabled these paths read no clock and
allocate nothing.

- `cagents::workspace_pipeline=debug` records the inclusive wall time of each
  shared-model update, including its projection tail, and of each replica
  snapshot timer and capture.
- `cagents::workspace_projection=trace` records whether each update projected
  one scope or the whole workspace, with the reason when it fell back. A unit
  fixture's eligibility does not show that a native workload qualifies, so
  count selected and full projections in the native run.

`cagents::workspace_pipeline=debug` also splits each update of model edges
into phases: `edge_install` for installing an edge's rows and views,
`edge_apply` for the rest of its handling, and `run_settle` for the one
complete reconciliation a run of edges owes. That reconciliation is split again,
from `reconcile_projects` to `reconcile_naming`, so its own walks show apart
from the shared views' projection (`reconcile_shared_views`). The structural
projection is split in turn, from `shared_topology` to `shared_postlude`, so
its admission, overlay, per-view projection, save and release stages show
apart. The ignored `changing_edge_timing` workload in
`channel_open_workload/measurements.rs`, built with the `cagents-ui`
`measurements` feature, reports these stages offline for edges that each
rename one agent in the large workspace. An edge that
changes nothing the window holds, such as the observer's copy of this window's
own receipt, skips the reconciliation and the projection after it. At
`cagents::workspace_projection=trace`, each such edge is logged as "Skipped an
edge that changed nothing", or the log gives the reason it reconciled anyway.

Measure edits on the generated large workspace with fixture agents streaming,
one of them visible, and drive a fixed number of pane title edits at a fixed
interval through `ApplyWorkspaceEdit` from a separate client. Compare UI
main-thread CPU and the UI thread trace's update and frame times over the edit
interval on both sides.

Start the native evidence session with `--ui-trace --workspace-trace` to
record both inclusive update time and the selected/full projection decisions.
`scripts/native-evidence open-window window-2` opens the peer through the
development runner using the same recorded binaries, without compiling under
the native lock. Its trace is `logs/ui-SIDE-window-2.log`; the primary trace
is `logs/ui-SIDE.log`.

The current-main comparison for the UI half of this work is tracked in
[#2789](https://github.com/CarsonBurke/cagents/pull/2789). Its measurement table
identifies the actual application revisions, workload, raw receipts and
qualifications; historical #2573 results are not measurements of this branch.

## Native chat viewport

Run the headless viewport contract with optimized application code, separately
from native application measurements. Like the other timing workloads, it
compiles only with the `measurements` feature:

```sh
scripts/cargo-gate test --locked -p cagents-ui --features measurements \
  --profile dev-runtime --config 'profile.dev-runtime.opt-level=2' \
  --config 'profile.dev-runtime.debug-assertions=false' --lib \
  chat_ui::view::frame_cost::measurements::viewport_cost_with_a_megabyte_answer_and_three_hundred_tools \
  -- --ignored --nocapture --test-threads=1
```

The workload compares a 16 KiB answer with ten tool rows against single 1 MiB
paragraph, many-paragraph and fenced-code answers with 300 tool rows, at a fixed
viewport. It warms the real pane/composer, then records refresh separately from
view, native widget layout, pointer update, headless draw and widget/cache
disposal CPU time. The event total includes those latter stages. Its median must
be at most 2 ms and at most twice the small workload. These are explicit test
budgets, not claims of achieved results. The test excludes GPU submission and
compositor presentation. Run the neighboring long-streaming workloads separately
for a busy parent and a selected running child whose parent is idle. Streaming
fixtures apply validated `Presentation` deltas and record append lineage. They
complete and verify each current rendered publication before sampling its steady
frame, and separately report synchronous fixture wall time for refresh, the owned
parser engine, installation and geometry settling. This phase is diagnostic work
attribution, not native worker scheduling/input latency. An unconsumed new source
or a Loading placeholder cannot count as the rendered streaming workload. Native
80-delta/second input and completion timing must be measured separately.

A native comparison must use the same scripted provider, workload text, pane
geometry and build profile on both revisions. Record the exact commit and dirty
state, process identity, sampled UI CPU/RSS/PSS, and time boundaries alongside
raw samples. Exercise `huge 1024`, `stream 300 300`, 43 composer characters,
40 wheel notches, Find, selection/copy, and a hidden `tools 300` child. Opening
the 1 MiB answer has a 150 MB RSS growth budget. Switching away keeps the
most recently hidden chats warm (`crates/cagents-ui-transcript/src/chat_ui/warm.rs`): at most 8,
within an estimated 96 MiB of heap together, and none over 32 MiB, which goes
cold as it hides. The estimate is calibrated against the heap cooling frees,
measured by `frame_cost::measurements::what_a_warm_hidden_chat_holds`, and
allows 2 MiB for the chat's widgets, which the workspace keeps so that
returning to the channel doesn't build them again; `mise run budget:ui` also
prints what they hold. Those of a chat that read a picture while it was shown
are not kept, as they would hold on to pixels that other chats may need. A chat
that isn't warm, or was never shown, gives up what was prepared of its messages
and keeps the messages, usually about a third of a megabyte: opening it then
reads nothing from the daemon first. The window keeps up to 64 MiB of these
cold transcripts, the ones left last first. A hidden read can briefly exceed
that budget. When its reply grows the transcript, the window trims again on
the next delivery of chat updates. After switching away from a chat that
goes cold, the UI must return within 30 MB of its prior baseline plus its
messages; while chats are warm, within 30 MB of that baseline plus their
estimate. Record RSS for 1, 4, 8 and 9 hidden chats, the ninth sending the first
cold. Freed heap is not always returned to the system, so compare RSS after the
repeat cycles too, not only after the first. Repeat hide/reveal and close
cycles, including Hide tab. Use the isolated development runner described in
[development.md](development.md), preserving existing sessions.

Full-context shaping holds one output permit through UI consumption; queued
completion messages do not release it. Accepted installation releases the permit
while the visible paragraph keeps its geometry. Discarded results retain the
permit through background disposal. Parser and shaper workers wait for earlier
retirement before allocating another generation. A hide can retire its existing
active graph as one batch; this bounds generation amplification, not total live
glyph storage or process RSS. Optional `cagents::memory=trace` includes pending
retirement item counts for native visit/hide qualification. Actual permit release
also publishes one coalesced availability event; visible deferred readers retry
without depending on unrelated input, provider output, or another redraw. Parser
disposal checks continuation/reference allocations even when the document has no
rendered items. The selected growing source retains its Markdown parser
continuation across verified appends. A changed fence rebuilds its syntax
palettes on the worker; only unchanged matching fences share prepared palettes.
Worker placement does not establish acceptable streaming CPU or input latency;
those costs remain part of native qualification.

Nested reader bookmarks retain a byte length and full source digest, alongside
geometry and the exact logical reader identity. After hiding releases bodies,
the admitted parser worker verifies that exact prefix in the authoritative new
code/tool source, including its partial final hash chunk. Only the matching
context/reader bookmark advances to the verified new digest. Inputs and outputs
are bounded by the existing 1,024 bookmark entries; unbookmarked sources need no
extra verification pass. No source bytes or acceptance graph remain hidden.
Changed tools with exact remembered reader paths use the same admitted worker
even while collapsed. Reopening preserves pending verification; installation
uses the current disclosure state. The worker also builds immutable tool text
and source descriptors, shared through visible collapse/reopen instead of
rehashing/copying the full body during UI installation. Hiding evicts these
body owners with the rest of the cache. A rewrite cannot overwrite a valid
bookmark before verification.

Literal user messages use the same admitted preparation engine without Markdown
interpretation. The worker prepares their full text, legacy collapsed preview
and selection checkpoints. Cold views show a bounded preview until the exact
current source is ready. A queued first message moves its canonical string into
an immutable local source and retains the same source reservation through its
final raw destruction, including cancellation before a subscription starts.
Compact local follow-ups prepare their preview at explicit submission. Provider
queue previews reuse immutable records across unrelated publications; changed
records are copied only within the existing 128-message, 16 KiB source-preview
limits, with the existing truncation marker appended. Comparing those bounded
sources on a changed snapshot remains UI work.
Copy resolves the exact current record at explicit intent and preserves raw
bytes independently of its displayed preview.

Search results, Notice bodies and Image descriptions/paths use the same admitted
literal preparation boundary. Stable logical readers preserve their displayed
text for selection and Find without interpreting it as Markdown. Search fields
share prepared document storage; long Notice previews preserve the existing
three-line policy. Ready values must match the current canonical item before
installation, and rejected or evicted payloads use the existing reclaimer.

Find counts matching messages and steps in the whole conversation. The daemon
searches its cache beyond the loaded window on its own read-only connection,
one bounded answer (8 MiB, 50 ms or 512 matches) per request, and keeps no state
between them. In the window, raw group discovery, provider-aware disclosure plans,
rendered-block lookup and lazy visible Flow highlights share one try-admitted
worker. A fixed aggregate small-input path handles tiny searches synchronously.
Unicode query folding and its matcher table are shared across phases. Large
sources are scanned on the worker, with cancellation checked inside both query
preparation and source matching. Highlights bind the exact painted ready source;
their existing 4,096-range limit applies to each block. Output reservations stay
with painted range owners, including retained widget clones.
Retained Flow widgets read current marks against the exact ready prefix they
paint, so an asynchronous completion does not require rebuilding the element.
A late per-block limit notice appears below the text without moving its glyph
origin. Accepted query contexts carry a separate render revision when their
exact tool-disclosure bindings change; unrelated publications reuse it.

Link destinations share immutable storage through parser output, native spans,
hit testing and reader actions. Rendering does not clone a long URL just because
its displayed label is short. Resolving a clicked destination remains explicit
UI work and preserves its complete destination.

Every normal raw outcome, including failure, retains the same admission through
message consumption or background disposal. Query and attempt epochs reject old
errors before they can change a newer search. Metadata pressure retires displaced
plans and waits for actual metadata capacity release, independently of worker-slot
wakes. Pending searches and failed searches have distinct visible states; failure
does not masquerade as a successful zero-match result. Exact unchanged groups can
remain available during unrelated streamed publications while changed groups
await current indexing.

Each selected group is resolved to its first matching rendered logical block and
UTF-8 byte. Navigation
then realizes cheap offscreen descriptors, mounted chunks and actual ready glyph
geometry, including horizontal readers. One initial coarse realization may be
needed while matching worker geometry is pending; it belongs to the intent's
maximum sixteen actual coordinate corrections and absolute thirty-second
deadline. Waiting for that geometry does not consume further corrections,
including across verified source publications or unrelated completion wakes.
Parser and shape completions wake pending geometry without a timer subscription.
Matching metadata without rendered plaintext keeps the coarse group anchor.
Loading is never an exact glyph match.
Independent intent and rendered-document epochs guard both async replies and
the eventual native scroll mutation. Query/context/disclosure/hide changes and
native wheel, thumb, selection drag, touch, resize and keyboard navigation revoke
queued corrections. A Find scroll does not masquerade as new user input.

The final owners of parser requests, canonical continuations and logical
selection catalogs transfer their raw allocations to the same reclaimer. This
also covers subscriptions and retained widgets that outlive cache eviction.
Canceled and discarded work releases reservations after its actual owned payloads.
Independent native widget/read clones still contribute to measured event and
cache-disposal costs; this is not a guarantee that every UI allocation frees on
the reclaimer.

The pane inspector's diagnostics disclose known source, prepared-presentation
and logical-selection payload owners for the selected chat. These counters
exclude opaque parser/font/renderer/image allocations and allocator retention;
they are not RSS or a complete heap estimate. Use process measurements to verify
residency budgets rather than inferring them from logical byte counts.

Transcript row factories share one UI-local immutable AST root per parser
publication, using index paths for quotes, lists and table cells. Ordinary
publications clone that graph once on the parser worker; the unchanged
inline/code text backing is shared. This removes recursive factory clones
during view rebuilding. Final raw graph disposal runs on the persistent
reclaimer even when retained widgets outlive the cache. Raw graphs in rejected
output are dropped inside the existing retirement batch before its FIFO
barrier. Coordination recognition and all rich prompt, brief
and result parts use the same provider-aware admitted parser worker; the UI
detects preparation candidates from bounded item metadata. Exact-source
disclosure changes reuse those parts and their palettes. Canonical coordination
graphs and recognition
metadata also retire off the UI thread. Process measurements must include the
extra publication graph containers. The worker also prepares aggregate subtree
sizes, code line counts and row estimates. A recursive tree of short quote/list
children cannot opt into a dense column merely because each immediate list is
small. Rows share slices of one flat logical outline. Binding that outline to
an item/root namespace first visits logical metadata on the UI thread; later
views reuse the binding. Virtual column geometry/index rebuilding still visits
its aliases on a revision change. These costs are not claimed constant-time or
small for arbitrary rich documents.
Actual native rich/hide CPU, RSS/PSS/HWM and input/frame qualification remains
required.

Parser admission retains at most 128 selected-source entries and 72 MiB of
queued source bytes; these are source reservations, not RSS estimates.
Temporary pressure leaves the immutable source in its authoritative snapshot
and resumes automatically from a metadata cursor after entry or final
source-lease release. Each resumed pump visits at most 128 positions; initial
cache enumeration still visits the selected history. The watch sends a
current-state event when subscribed so an idle UI cannot miss capacity released
during subscription installation. Newest text gets first admission; historical
inputs retain deterministic order. Sources that individually cannot fit the
budget remain explicit errors. No shell/JSON parse runs on the UI during
pressure; commands of at most 2,048 bytes can be excluded using the
recognizer's existing program-name predicate. Full rich coordination parts are
still reparsed on changed publications; off-thread ownership does not make this
cost incremental.

A finished parse waits for the window and gives its parser to the next input.
The window is told once and installs all that waits in one update, so a chat
with hundreds of messages to parse opens in a few frames rather than one for
every two messages. At most 1 MiB of source waits for each chat, or one larger
message. A parse that finds no room keeps its parser until the window comes or
the chat hides.

A conversation that comes into view, or whose messages arrive while it is in
view, waits up to 8 ms in that same update for the rows of its first screen
(`Runtime::settle_opening`), so the first frame shows them instead of
placeholders. What takes longer appears a frame or more later, as before.

## Memory beside other apps

`tests/fixtures/app-memory-scene.sh BENCH_DIR APP ROUND` measures how much
memory cagents, VS Code, T3 Code or Orca uses for the same work. Each run
starts the published build with an empty home on a private headless desktop,
opens the same repository, and measures; then it opens ten terminals that each
print 5,000 lines of coloured output, and measures again. The script's header
says what BENCH_DIR holds. A run takes about three minutes and a native
session slot.

Memory is the PSS of every process running from the app's own directory, plus
its share of swap, so pages an app's processes share count once. A library that
programs outside the app also use is divided among them all, so it depends a
little on what else runs. Shells, the commands in terminals, helpers from
elsewhere such as `git`, and the desktop are left out. What the graphics driver
holds has its own column, which adds video memory and the system memory it
uses. Each number is read once the app has been left alone for 20 s.

Reference on fw16 (Ryzen 7 7840HS, 46 GiB, Fedora 44), three runs each, two apps
at a time. Median and range, in MiB:

| App | Project open | With ten terminals | Graphics memory | Idle CPU |
| --- | ---: | ---: | ---: | ---: |
| cagents 0.2.19 | 164 (127–164) | 222 (216–246) | 160 | 0.2% |
| T3 Code 0.1.18 | 697 (696–703) | 735 (726–738) | 103 | 2.0% |
| Orca 1.4.323 | 981 (955–988) | 848 (845–855) | 103 | 7.4% |
| VS Code 1.151.1 | 1,214 (1,147–1,315) | 1,063 (972–1,074) | 177 | 0.9% |

Graphics memory and idle CPU, as a share of one core, are with ten terminals.
Every run is in
[`fixtures/app-memory-reference.json`](../fixtures/app-memory-reference.json).
T3 Code's and Orca's first runs were discarded and repeated: the driver typed
before a terminal was ready, so fewer than ten ran the work. The script now
waits for each terminal and fails a run that doesn't end with ten.

The website's memory chart is drawn from that file, with ten terminals open.

What to know before comparing:

- Nothing is signed in and no agent runs, so this is what the apps cost by
  themselves. Claude Code and Codex use memory of their own in any of them.
- Every app keeps its default settings, including how much terminal history it
  keeps, except that VS Code doesn't ask whether to trust the project. VS Code
  opens its Copilot pane, and Orca two terminals of its own besides the ten.
- cagents holds more graphics memory than T3 Code and Orca. On a computer whose
  graphics share the system's memory, that comes out of the same RAM.
- cagents shows its last two terminals side by side; the others show one.
- cagents' optional browser pane, which runs Chromium, was not opened.
- The Electron apps run with a remote debugging port, which is how the script
  drives them.
- The host is shared, and one with less free memory swaps more or makes an app
  collect garbage sooner. Take the CPU column as indicative only.

## Memory a process has freed

glibc raises its limits with the largest block a process has freed: blocks of
up to 32 MiB then come from malloc's arenas, and each arena keeps up to 64 MiB
of free memory at its end. One long transcript read on each of a few threads is
enough to get there. `cagents::heap` therefore fixes both limits at 1 MiB for
the daemon and for the `--cagents-native-actor` processes of Claude,
Antigravity, Muse and Oh My Pi chats, and the daemon shares eight arenas
between its threads. A chat's process also returns the free pages between its
live allocations 2 s after it has read its history, and 2 s after its provider
is paused. Codex's `--cagents-native-holder` processes and terminals' holders
start before `main` and keep glibc's limits.

The cost is faulting in fresh pages for each block of 1 MiB or more. On an idle
Ryzen workstation, allocating, filling and freeing 3 MiB takes about 0.44 ms
instead of 0.02, and growing a string to 4 MiB by doubling 0.6 ms instead of
0.03. On fw16 under load both are several times that.

To try other limits, set `MALLOC_MMAP_THRESHOLD_`, `MALLOC_TRIM_THRESHOLD_`,
`MALLOC_ARENA_MAX` or `GLIBC_TUNABLES` in the daemon's environment; each one
set there replaces the built-in value. #11590 compares several.

## Idle retained actors

Each Claude, Antigravity, Muse or Oh My Pi chat keeps a `cagents-native
--cagents-native-actor` process alive between turns. An idle actor should not
wake: its serve loop reaps adopted tool orphans when a child exits, read from a
signalfd, and its `cagents-commands` cgroup sweeper backs off from 1 s to 8 s
once a provider that reports its own activity has been quiet.

`scripts/measure-idle-wakeups` counts context switches and on-CPU time per
thread name from `/proc` alone, without signalling anything, so it is safe to
run against the actors of a live session:

```sh
scripts/measure-idle-wakeups --seconds 60
```

`scripts/measure-idle-actors BIN_DIR [COUNT] [SECONDS]` builds a private
fixture (HOME, XDG directories, runtime directory and project) from a matched
`cagents` and `cagentsd`, spawns COUNT agents with the offline fixture provider
one at a time, waits for each to settle, then reports RSS, PSS and private
memory from `smaps_rollup` for the fixture daemon, actors and providers before
counting actor wakeups. Run it at both one and twenty actors for a memory
comparison. It removes every process and directory it created on exit. Run it
from a genuine user shell, such as `ssh fw16`; it refuses agent authority.
Set `CAGENTS_IDLE_ACTOR_FRAME_BYTES=2097152` when comparing a fix for idle
protocol-frame retention: the fixture emits one 2 MiB tool result per actor,
then waits for every actor to settle before the census.

Reference on fw16, release 0.2.19, short chats:

| PSS | 1 chat | 11 chats |
| --- | ---: | ---: |
| Daemon | 39.6 MiB | 37.4 MiB |
| Chat processes together | 11.9 MiB | 44.7 MiB |

So with several open, a waiting chat takes about 4 MiB, as they share most of
the first one's memory. The provider's own process is not included.

`scripts/measure-cagents-memory --environ NAME=VALUE` is the same read-only
RSS/PSS census for a native development session, including its UI. Pass the
session's private runtime directory so it cannot include another session.

Reference on fw16 (Ryzen 7 7840HS, 16 threads), `dev-runtime`, 45 idle actors,
60 s, `0b8b9aace` (before) against `6e62e851a` (after). The host was shared
with other builds, so treat CPU as indicative; the wakeup counts are timer
periods and barely depend on load.

| Wakeups/s | Before | After |
| --- | --- | --- |
| `cagents-native` (serve loop) | 188.47 | 0 |
| `cagents-command` (cgroup sweep) | 46.30 | 5.92 |
| `cagents-chat` | 0 | 0 |
| Total | 234.77 | 5.92 |
| Per actor | 5.22 | 0.13 |

CPU across all 45 actors fell from 3.32% to 0.08% of one core.

`/proc` truncates the `cagents-commands` thread name to `cagents-command`.
The remaining wakeups are that sweeper's 8 s ceiling, about one per actor every
7.6 s: cgroup v2 has no fork notification, so the sweep is what finds a command
started without an announcement.

An idle Claude chat out of sight also looks for a new title in its transcript:
within 30 s until it has been idle for half an hour, then within a sixtieth of
the time idle, up to 10 minutes. Those waits leave a third of their length as
timer slack. A file watch would need no timer, but the user has 128 or 256
inotify instances for all their apps, and each chat is a process that would
hold its own.

## Idle Codex app-servers

On Linux, affected Codex versions watch the nearest existing parent of
missing configuration and skill directories. When `/etc/codex` is missing,
every app-server watches `/etc`. Opens of files such as `/etc/ld.so.cache`
then wake each server even with no turn in progress. Codex discards these
events after its watcher has received them. [Upstream Codex issue #49881](https://github.com/openai/codex/issues/49881)

`mise run doctor` checks that local `/etc/codex` resolves to a directory when
Codex is on PATH.
On a machine you administer, create the directory if it is absent:

```sh
sudo mkdir -p -m 0755 /etc/codex
```

An empty directory is sufficient for the system configuration watch to move
off `/etc`. Start a fresh app-server to verify the new watch. Keep any
existing administrator configuration and permissions as they are.

## Work board polling

The daemon's Work board keeps each open project's Git facts current without
running Git while nothing happens. The Git watcher sees Git's bookkeeping in
every worktree (its `HEAD`, index, refs, and the worktree list), a few
directories each. Each monitor on Linux budgets a quarter of the user's
inotify watch limit, up to 32,768 directories, with an 8,192-directory fallback.
Within that budget it also watches
the files of the worktrees a session runs in and of the primary checkout,
then those with uncommitted changes or work in the last three hours. A scan
follows an event and reads only what it moved: the worktree list after a
topology change, the refs after a ref or configuration change, and the
status of each worktree the event named or whose branch moved. Where a new
registration may have missed events, it also reads the worktrees whose index
changed since their last read, or whose own branch's or shared settings did. A
worktree whose files are not watched is read every 15 s only while an agent works
there or its files changed in the last four minutes, and otherwise once its
status is stale and someone comes to look at the board, as a window comes into
view or regains focus. A status is stale when it is older than a twentieth of
the time since anything last happened in the worktree, but never before 2
minutes and always after 12 hours. One scan reads up to 32 stale worktrees, the
last ones something happened in first, so what changes meanwhile shows between
two of them. A request for a fresh board re-reads every worktree.

Once a minute the daemon writes down the statuses it has read since, each with
the commit checked out and a digest of the worktree's index and configuration.
A daemon that starts goes by those where all of that is still so, and reads the
rest before its first board. Once its watches are registered it reads the
worktrees whose files it means to watch, those with uncommitted changes among
them, where an edit may have been missed. An edit made elsewhere while no daemon
ran shows as one made while a daemon runs does: once the status is stale, by an
age that went on meanwhile, and someone comes to look. The first edit in a clean
worktree is written down as soon as it is read, for an update can end the daemon
before the minute is over.

A project whose bookkeeping cannot be watched is polled: each worktree comes due
on its own, every 15 s while live and every 120 s otherwise, with the refs at
each poll and the worktree list every 120 s. A watched directory that goes away,
as when a worktree is removed, a rebase ends or a tracked folder is deleted,
leaves its project unwatched until the watches are registered again, usually
within seconds. What Git wrote until then was seen, so the 120 s count from the
loss. The loss also has every worktree read again whose files the board wants
watched, whether or not the budget reaches it.

GitHub is read with `gh`. While a board is being read, each repository is asked
every 30 seconds, otherwise every 10 minutes, enough to keep merges and pins
current. Repositories several projects share are asked about once. A poll
starts with a conditional REST request for the user's latest changes there; a
`304` costs none of the account's rate limit. The user's pull requests are read
again only when that shows a change, while checks run or GitHub works out a
merge, or once the last read is old: 5 minutes while watched, 30 minutes
otherwise or with nothing open. That read is one GraphQL request per 25 open
pull requests, up to 50, which counts their checks by state, and one more per 10
whose counts, commit or date moved, which lists theirs. If GitHub fails to
answer it, or takes too long, every check is listed at once instead, and for the
next 30 minutes. Every check is listed again,
10 pull requests to a request and one request per further hundred checks of any
of them, when someone asks for a refresh, when the last read is over 10 minutes
old, and every 15 minutes: two checks run again can trade places without
changing the counts. A checked-out branch whose pull request someone else
opened costs one cached lookup. Failures back off, and a
project without a GitHub remote is asked again hourly. `--fresh` reuses a scan
or listing from the last five seconds. It, and a merge made in cagents, also ask
sooner about checked-out branches with someone else's pull request or none: one
batch of up to 50, leaving out those whose pull request merged at the commit
checked out.

Before, a project past the budget re-read every worktree's status every
120 s and a covered one every 10 minutes, and the publisher reassembled a
watched board every 5 s. On a workstation, an installed daemon with a few
hundred worktrees ran about three `git status` per second. Its
measured disk reads, 6 to 48 MB/s, were almost all major page faults in its
own executable from the scan threads under memory pressure, not Git's or
transcript reads: what an idle daemon costs follows how often it runs code.

Before, someone who came back to the board also had every worktree whose files
are not watched read again once its status was 2 minutes old, all in one scan,
and nothing that happened meanwhile showed until it ended. By the ages of the
1,675 worktrees on one workstation's board, coming back now reads 18 of them
after 3 minutes, 49 after an hour, 252 after four and all of them after twelve;
this is worked out from the rule, not measured. In the fixture below every
worktree is new, so all 246 unwatched ones are stale after 2 minutes with either
rule, and it shows what reading them 32 at a time does: with 400 worktrees of
200 directories, a commit made as the reads began reached the board after 2.1
and 2.6 s, where it took 5.2 and 24.6 s before.

Before, a watched directory that went away had every status over 105 s old read
again at once, which is nearly every worktree of the project. On that
workstation, with agents at work in a project of 1,113 worktrees, it happened
eight times in 26 minutes, for 48 to 83 s of CPU and mostly about 6 GB of disk
reads each time. In the fixture below, with 400 worktrees of 200 directories and
the daemon's clock four hours ahead, removing one had the other 400 read, for
7.4 and 8.3 s of CPU. Now 13 are read, the project's own checkout and the 12
with uncommitted changes, for 0.8 s. A commit made a second after the removal
reaches the board after 1.5 and 1.7 s, where it took 19 and 57 s.

Before, a daemon that started, as after an update or with the computer, read
every status before its board had anything on it. In the same fixture, someone
looking then got an empty board after 5 to 7 s and the whole one after 10, 28 and
39 s, for 437 Git commands and 6.5 to 8.1 s of CPU. Now they get the whole board
after 0.4, 0.6 and 1.8 s, for 37 commands, 12 of them `git status`, and about 1 s
of CPU. The times vary with what else the machine does; the counts were the same
in all three rounds.

`scripts/measure-work-polling BIN_DIR [WORKTREES] [SECONDS] [ACTIVE]
[DIRECTORIES] [HOURS]` builds a private fixture from a matched `cagents` and
`cagentsd`: a project of WORKTREES worktrees (default 250) with DIRECTORIES
tracked directories each (default 40), and ACTIVE (default 3) freshly edited
worktrees. Choose enough directories to exceed the daemon's watch budget
when measuring polling. The script first reports the
load: when every checkout had a status, when the daemon held all the watches
it then kept, and the Git commands and CPU until the daemon settled. Then it
counts the Git commands and `git status` reads the daemon starts and the CPU
it and its exited children use over SECONDS (default 300). Commands are
counted from Git's own trace2 records, which every fixture process writes, so
even the shortest are seen; each is attributed to the process that started
it, and the CLI's are reported apart from the daemon's. It also reports
per-thread `/proc/PID/task/*/io` deltas, so `work-scan` read calls and bytes
can be compared directly, each thread's wakeups, and, where `systemd-run`
can place the daemon in its own scope, the block I/O of the daemon and its
Git processes together. Then someone comes to look at the board: a phone
allowed to follow this daemon watches it as a window does. The script reports
how soon they have a board, how long a commit made a second later in an
active worktree takes to reach it, and what the daemon read again for them.
Status is read again for that once it is 2 minutes old, so let SECONDS be more
than 120. Once every status is that old again, a worktree nobody works in is
removed, which takes a watched directory away, and the script reports the same
for that. The fixture's worktrees are all new, and so all read again for it. To
see a board of older ones, let the daemon's clock run HOURS (default 0) ahead, 4
as for the figures above; for someone looking, the status of most of them then
stays fresh for 12 minutes rather than 2. Last, the daemon is stopped and
started again, and the script reports how soon someone looking has the whole
board back and what the new daemon reads. The fixture's processes and setup
commits read no Git configuration outside it. It removes everything it created
on exit and refuses agent authority; run it from `ssh fw16`.

An idle project on fw16 (Ryzen 7 7840HS), `dev-runtime`, 800 worktrees of
200 tracked directories, none active, 180 s after the load, `348b2ff29`
(before) against this change (after). Block I/O is the daemon's cgroup,
which includes its Git processes; wakeups are the daemon's context switches:

| | Before | After |
| --- | --- | --- |
| Git processes | 804 | 0 |
| `git status` per second | 4.45 | 0 |
| Git CPU, % of one core | 4.50 | 0 |
| Daemon CPU, % of one core | 0.24 | 0.01 |
| Block reads over the 180 s | 31.7–51.4 MB | 0–1.0 MB |
| Daemon wakeups per second | 15.5 | 1.7 |
| `work-scan` wakeups per second | 13.8 | 0 |

The remaining wakeups are the tray (1.2/s) and the async runtime. The load
is unchanged here, 2,408 Git processes against 2,411, because every fixture
worktree was just made and so has its files watched within the budget, and
the load still reads each status twice: once to plan and once after its
watches are registered. A build that watched only bookkeeping in such
worktrees loaded with 1,608 and held 2,609 watches rather than 8,994.

Earlier reference, 250 worktrees, 3 active, 300 s, `0ac78d249` (before)
against `9b8523e9a` (after), when every worktree was still polled:

| | Before | After |
| --- | --- | --- |
| `git status` per second | 15.79 | 2.47 |
| Git CPU, % of one core | 7.22 | 1.71 |
| Daemon CPU, % of one core | 1.83 | 0.45 |

### When the default branch moves

Every branch and detached checkout is compared with the default branch, so all
of them are compared again when it moves. One `git for-each-ref` counted the
branches. Each detached checkout, which no ref names, took a `git rev-list`,
and each merged pull request whose head was never fetched took a
`git merge-base --is-ancestor`, to learn whether the default branch holds the
local commit.

The last question needs no command: a commit that adds nothing to the default
branch is one it holds, and the counts already say so. The commits of branches
and detached checkouts are now counted together in three commands: which of
them are here, what they all share, and one listing of the commits beyond
that. A read takes up to 2,048 commits. One that fails, such as for a damaged
history, is split in half until the commit at fault is alone. That one is
counted by itself, as are any left without a partner and whatever still fails
after 32 failures. A read that lists more than 16 MB, about 200,000 commits,
or takes too long is not split, since each half could take as long again: all
its commits are counted one at a time.

Git is given commits, never ref names. `git for-each-ref` looks a ref up again
to compute `%(ahead-behind)`, so beside a branch that has just moved it can
print the counts of one commit and the ID of another, and unlanded work could
pass for landed.

Processes and CPU per move of the default branch, replayed with read-only
commands against two busy projects (Git 2.56.1):

| | Before | After |
| --- | --- | --- |
| 445 worktrees, 38 detached, 162 missing merged heads | 201, about 15 s | 3, 0.4 s |
| 1,032 worktrees, 302 detached, no missing merged heads | 303, 3.6 s | 3, 0.07 s |

An installed 0.2.21 daemon started the same 162 `git merge-base`, for 9.3 s of
CPU, and 39 `git rev-list`, for 1.7 s, within 12 s of one such move in the
first project.

### Listing the branches

Each move of a ref lists all of a project's branches again, and the listing
asks for nothing but what Git keeps in a ref. For a date Git opens the commit
of every branch, and for the path a branch is checked out at it reads the
`HEAD` of every worktree. In a project with 7,013 branches and 1,260 worktrees
a listing took 86 ms with both, 45 ms without the dates and 12 ms with
neither, nearly all of it CPU (medians of three, everything cached, Git
2.56.1). In daily use, where the commits had often left the page cache, 113
listings with both also read 22 MB each on average. The board dates only the
commits it shows. A commit's date never changes, so each is read once, all new
ones in one `git log`, which takes 17 ms for a thousand.

### Watch planning

A watch plan needs each worktree's Git directories and the paths its index
tracks. It read the directories with two `git rev-parse` processes per
worktree and the paths with `git ls-files`, and the window's fallback scan,
which names every worktree, repeated all three each minute. The directories
now come from the checkout's `.git` marker and `commondir`, as Git's own
discovery reads them. On a local filesystem whose attributes show every
write, such as ext4, btrfs, XFS or tmpfs, a census is kept while its index
file keeps the inode, size and times it had when read: Git renames a new index
over the old one, and an in-place writer is missed only if it keeps the same
size within one timestamp tick. On any other filesystem the index is read
again each time.

What an index tracks is held by directory, and a directory that holds the same
in several worktrees is held once, however deep it is. So a branch that adds a
file costs the directories on the way to it, not another list of the whole
checkout. The plan goes down only into directories that are on disk: one that a
sparse checkout leaves out takes one look, and what is below it none. On fw16,
optimized, with 150 worktrees of 44,800 files in 5,600 directories, 20 of them
on disk, that each track one file of their own (before is `d725329819`):

| | Before | After |
| --- | --- | --- |
| Heap and stacks once the project is loaded | 542 MiB | 29 MiB |
| CPU to load it: the daemon, its Git | 20.7 s, 22.9 s | 8.9 s, 15.6 s |
| CPU after a file is added to one worktree | 1.1 s, 3.3 s | 0.2 s, 0.1 s |
| CPU after a file is added to another | 0.7 s, 3.8 s | 0.2 s, 0.1 s |
| Directories watched | 580 | 4,060 |

What Git is spared after a file is added comes from the watches. The worktrees
had all changed within four minutes, so each was read every 15 s unless the
budget reached it, and it now reaches all 150. With every directory on disk it
would reach five of them, before as after.

The daemon's first load on fw16, `dev-runtime`, 3 active worktrees,
`c82fe6d5c` (before) against `eb04813f3` (after), a build of this change
before review made it find shared censuses lazily and keep none on a
filesystem it does not know; neither changes what a local fixture runs. The
host was shared with other work:

| Worktrees | Daemon load Git commands, before | After | `git rev-parse`, before | After |
| --- | --- | --- | --- | --- |
| 250 | 1,263 | 761 | 502 | 0 |
| 1,000 | 5,013 | 3,011 | 2,002 | 0 |
| 3,000 | 15,020 | 9,018 | 6,002 | 0 |

Those runs counted every fixture process's commands as the daemon's. The one
other, which the counts above leave out, is the `git rev-parse` of the CLI's
`cagents project open`, as a later run at 250 worktrees that attributes each
command showed (761 for the daemon, that one for the CLI); before, the
daemon's are exactly two per checkout. At 3,000 worktrees the daemon's first
watch was registered about 49 s after the project opened rather than 57 s;
those runs timed the first watch rather than the last, so both are
approximate. The load used 3.7 s of daemon CPU rather than 6.2 s, and 25.2 s
of Git CPU rather than 32.9 s. Polling over the 180 s after the load is
unchanged: 1.58, 5.74 and 16.86 `git status` reads per second at 250, 1,000
and 3,000 worktrees, because the watch budget leaves each project uncovered.
The load still reads every status twice: once in the scan that builds the
plan, and once after its watches are registered.

The window gains most. With a 1,000-worktree project open in the native app
on the same host, and counted from trace2 over 180 s once the load had
settled, the window started 11,473 Git commands (63.7 per second) before and
4,006 (22.3 per second) after: one `git status` and one `git config` per
worktree per fallback scan. Its own CPU fell from 3.7% to 1.3% of a core, and
its Git children's from 18.6% to 6.1%.

## Git watcher during builds

The daemon's Git watcher (`notify-rs inotify loop`, from the `notify` crate)
covers each project's tracked directories and Git metadata. It asks the kernel
for changes only: creations, removals, renames, content and metadata writes.
An inotify watch that includes opens wakes the thread whenever `git status`, a
compiler or an editor merely reads a watched file or lists a watched directory.
Ignored output such as `target/` is never watched, because content watches come
from the tracked-directory census.

`scripts/measure-watch-wakeups BIN_DIR [SECONDS]` opens a shared clone of the
checkout as the only project of a private daemon fixture. It then checks the
clone's CLI through the build gate over and over, touching `src/main.rs` before
each check, while `scripts/measure-idle-wakeups` counts the daemon's threads.
Run it from a genuine user shell on the build host, with rustup's Cargo first
on `PATH`:

```sh
scripts/measure-watch-wakeups ~/.local/state/cev/watch/target-after/dev-runtime 120
```

Reference on fw16 (Ryzen 7 7840HS, 16 threads), `dev-runtime`, 120 s of
builds, `7c7430da9` (before, notify 8.2) against `3611b064f` (after, notify 9
with `EventKindMask::CORE`). Both sides used the same fixture from the after
checkout; the host was shared with other builds.

| Daemon, per second | Before | After |
| --- | --- | --- |
| `notify-rs inoti` wakeups | 937.08 | 0.47 |
| `work-scan` wakeups | 3.05 | 5.75 |
| All daemon threads, wakeups | 943.03 | 10.05 |
| All daemon threads, CPU % of a core | 0.81 | 0.10 |
| Checks completed | 26 | 49 |

`work-scan` wakes to read a worktree's status after a real change. It followed
the build rate on both sides, about 14 wakeups per check, so each touched source
still reaches the Work board. The watcher's remaining 0.47 wakeups/s are about
one per touch (0.41/s).

A live daemon with 8,715 watches across several large projects showed the same
pattern. A 60 s replica of its watch set saw 714 events/s, 701 of them opens.

## Saved Codex transcript pages

The opt-in host test measures the saved-history reader and page builder used
by `cagents transcript`. It creates a private Codex home for each process.
The fixture has 900 turns, about 16 MB of JSONL, and a mix of raw tool calls
and calls with richer completion records.

```sh
scratch=$(mktemp -d /var/tmp/cagents-transcript.XXXXXX)
python3 tests/fixtures/codex-transcript-benchmark.py "$scratch"
for scenario in latest near-tail deep append warm-deep; do
    CAGENTS_BUILD_REMOTE=local TMPDIR="$scratch" \
        CAGENTS_TRANSCRIPT_FIXTURE="$scratch" CAGENTS_TRANSCRIPT_SCENARIO="$scenario" \
        mise run test:host -- --lib \
        host::agent_execution::transcript::tests::measure_rollout_page -- --ignored --exact --nocapture
done
```

Each process reports page-building time, logical bytes read (`/proc/self/io`
`rchar`), process peak RSS, and a digest of the entries and earlier cursor.
Latest, near-tail (turn 890), and deep (turn 60) start with an empty daemon
cache. Append primes the cache with a latest read, then adds one turn.
Warm-deep repeats the same deep query.
Process peak RSS includes any priming read. The fixture copy can warm the
filesystem page cache.

To count records decoded during replay, run a separate sample with `CAGENTS_LOCAL_DEBUG=1`
and `RUST_LOG=cagents_chat_host::chat::protocol::codex::rollout=trace`. Sum the batch
`records` values after the `measuring` marker. For an uncached revision, the
turn index scans the whole file and validates candidate turn markers. Its
record count is the fixture's line count, including the appended turn when
applicable.

## Saved Claude transcript pages

`cagents transcript` reads a long Claude chat from the last 8 MiB of its
transcript, and more only when a page needs it. Its reader hands over pages and
nothing else (`create_claude_history_pages`): the chat's saved title can be
anywhere in the file, so looking for it reads all of it, and the command takes
the title from the session list. A window shows the title and still looks for it.

An opt-in host test writes a transcript of the given size and times its newest
page read both ways, then from an index of the whole file, and checks that all
three are the same. Build it optimized, then run the harness Cargo names:

```sh
CARGO_PROFILE_DEV_RUNTIME_OPT_LEVEL=2 scripts/cargo-gate test --locked \
    --no-default-features -p cagents-host --profile dev-runtime --lib --no-run
CAGENTS_TRANSCRIPT_MEGABYTES=200 target/dev-runtime/deps/cagents_host-HASH \
    --ignored --exact --nocapture \
    host::agent_execution::transcript::tests::measure_claude_page
```

Three runs each (#11571), on a shared workstation with the file in the page
cache. The middle column is what the command waited for before:

| Transcript | Page only | Page and title | Whole file indexed, and title |
| --- | --- | --- | --- |
| 64 MiB | 13-16 ms | 69-82 ms | 172-191 ms |
| 200 MiB | 15-16 ms | 210-232 ms | 613-721 ms |

The fixture's records are 4 KB of plain text each. With a real 199 MiB
transcript, the whole command took 157 ms before.

## Reference results

The `linux-headless-release-reference` fixture was recorded on a Ryzen 9 9900X,
an NVIDIA RTX 5090 (Vulkan UI), and a Sway 1.12 headless GLES2 compositor at
1280x800, scale 1.0. Raw samples and machine facts are in
`fixtures/linux-headless-release-reference.json`. It is a non-gating local
reference, not a physical-display baseline.

Redraw scheduling, five fresh-process runs, 1,280 samples:

| Median | p95 | p99 | Worst |
| --- | --- | --- | --- |
| 16.16 ms | 18.32 ms | 19.75 ms | 25.32 ms |

Terminal pipeline: the same reference records all nine untraced backend/IPC
workloads and a separate traced native run. Iced draw was the largest
instrumented CPU stage (4.06 s accumulated; 0.88 ms p95), ahead of snapshot
capture (1.30 s) and IPC encoding (1.19 s); concurrent stage totals are not
additive latency.

Native virtual-keyboard input to a matching compositor screencopy pixel,
including observer overhead, 100 samples each:

| Scenario | p95 | p99 |
| --- | --- | --- |
| One terminal | 37.85 ms | 47.91 ms |
| Plus three updating TUI terminals | 38.82 ms | 65.10 ms |

Both fit the 50/100 ms input budgets. This is an upper bound to
compositor-visible pixels, not presentation timestamps or physical scanout. The
settled idle native terminal produced no additional terminal draws and no
measurable UI CPU ticks in a three-second observation.
