# CEF frame-path spike (#5557, item 1)

Throwaway prototype, not product code. It has its own Cargo workspace, so no
product lane resolves it.

The path under test: CEF off-screen rendering with `shared_texture_enabled`
calls `OnAcceleratedPaint` with a pooled DMA-BUF. Inside the callback we import
it into a small Vulkan device of our own (ash, separate from any wgpu device),
copy the damaged rectangles into one of three DMA-BUFs we allocated and
exported ourselves, and wait on the fence. We then attach that buffer's cached
`zwp_linux_dmabuf_v1` `wl_buffer` to a desynchronized child subsurface, set up
like `crates/cagents-ui/src/browser/fallback.rs` (empty input region, buffer
scale 1, viewport destination), and commit. `wl_buffer.release` returns the
buffer to the pool. `wp_presentation` feedback records when each frame was
presented.

- `src/vk.rs` holds the Vulkan blitter, the swapchain allocation with DRM format
  modifiers, and the source import (cached by DMA-BUF inode).
- `src/wl.rs` holds the toplevel, the subsurface, linux-dmabuf v4 feedback and
  presentation feedback.
- `src/main.rs` holds the CEF app and handlers, the scroll and BeginFrame
  drivers, CPU and GPU sampling, and the JSON summary and per-frame CSVs.
- `session.sh` takes a shared native slot on fw16 (`scripts/native_slots.py`)
  and runs a scenario list inside a private `kwin_wayland --virtual`.
- `results/*.md` and `results/*.jsonl` hold the measured runs.
  `summarize.py` builds the tables.

## Build and run (on fw16)

```sh
# A flattened CEF 158.0.6 minimal distribution with libcef.so stripped. The
# minimal tarball's libcef.so carries 1.4 GB of debug info.
export CEF_PATH=/var/tmp/cagents-5557-spike/cefflat
scripts/cargo-gate build --release --manifest-path spikes/cef-frame-path/Cargo.toml
spikes/cef-frame-path/session.sh 1920 1080 spikes/cef-frame-path/scenarios/matrix1080.txt /var/tmp/out
```

Each scenario line sets environment variables:

| Variable | Meaning |
|---|---|
| `SPIKE_URL` | Page to load |
| `SPIKE_SECONDS` | Length of the measurement window |
| `SPIKE_WARMUP` | Wait after load before measuring |
| `SPIKE_SCROLL_DELTA` | Wheel delta per event; events go out at `SPIKE_SCROLL_HZ` (120 by default) |
| `SPIKE_FRAME_RATE` | `windowless_frame_rate` |
| `SPIKE_BEGIN` | `internal`, or `external:HZ` to drive `SendExternalBeginFrame` from a timer |
| `SPIKE_COPY` | `damage` or `full` |
| `SPIKE_CACHE_IMPORTS` | `1` reuses Vulkan imports of CEF's pool buffers; `0` imports every frame |
| `SPIKE_CEF_FLAGS` | Chromium switches, separated by `|` |
| `SPIKE_SNAP` | `1` takes a screenshot of the compositor output |
| `SPIKE_ASYNC` | `1` returns from `OnAcceleratedPaint` right after submitting the copy, and hands the copy's fence back through the dma-buf reservation objects (see below) |
| `SPIKE_SHARED` | `0` turns off `shared_texture_enabled` (software `OnPaint`) |
| `SPIKE_MODE` | `input` runs the scripted input pass in `src/input.rs` against `pages/input.html` and writes `LABEL-input.log` |
| `SPIKE_DSF` | Device scale factor returned from `GetScreenInfo`; the view is the window size divided by it |
| `SPIKE_SNAP_CMD` | Screenshot command; the output path is appended (`spectacle -b -n -f -o` by default) |

`session.sh` also reads `SPIKE_KWIN_SCALE` (the compositor's output scale) and
`SPIKE_IM=1`, which starts KWin with `im.sh` as its input method: the
prototype's scripted `zwp_input_method_v1` client in `src/im.rs`.

The pages are in `pages/`. `video.html` needs a `clip.webm`, which is not
committed. Make it with:

```sh
ffmpeg -f lavfi -i testsrc2=size=1920x1080:rate=60:duration=10 -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -b:v 6M clip.webm
```

## Required Chromium switch

On Wayland ozone, CEF 158 never calls `OnAcceleratedPaint` by default. viz logs
`Unable to allocate frame for first frame capture: OOM?`. The GPU process
allocates the capture buffers with `gbm_bo_create_with_modifiers` using the
compositor's modifier list; KWin advertises AMD DCC modifiers, radeonsi returns
2-3 plane buffers, and `VideoFrame::WrapMappableSharedImage` rejects them
(CEF issue 4354; unmerged Chromium CL https://crrev.com/c/8789062).
`--enable-features=Vulkan,DefaultANGLEVulkan,VulkanFromANGLE` works because,
once Vulkan initializes, Chromium filters the modifier list to the ones Vulkan
supports. It also moves CEF's raster to ANGLE on Vulkan, which on fw16 runs on
the discrete GPU. `AMD_DEBUG=nodcc` without the switch also works and keeps
everything on the integrated GPU, at a higher GPU cost there (`results/async4k.md`,
`results/gpu1080.md`). Chromium still logs `'--ozone-platform=wayland' is not
compatible with Vulkan`, yet chrome://gpu reports Vulkan as enabled with the
switch. `--ozone-platform=x11` under Xwayland works without the switch, but it
delivers `DRM_FORMAT_MOD_INVALID`.

## Input runs (`results/input/`)

Each `*-input.log` interleaves the page's DOM events (`SPIKE_EV`, `SPIKE_STATE`)
with what the host sent or received (`SPIKE_HOST`). Sessions:

| Files | Session | Scenario |
|---|---|---|
| `input-dsf1*`, `im-dsf1.log` | `SPIKE_IM=1` | `scenarios/input1.txt` |
| `input-dsf15*` (not x11), `im-dsf15.log` | `SPIKE_IM=1 SPIKE_KWIN_SCALE=1.5` | `input15.txt` |
| `input-dsf15-force*`, `input-dsf2*` | same | `input-dsf-probe.txt`, `input-dsf-software.txt` |
| `input-dsf15-vlog-wayland-input.log`, `dsf15-wayland-override-vlog.log` | same | `input-dsf-vlog.txt` |
| `input-dsf15-x11*`, `dsf15-x11-first-paint.log` | same plus `SPIKE_XWAYLAND=1` | `input-dsf-x11.txt` |
| `input-dsf15-auto-x11*` | same plus `SPIKE_XWAYLAND=1` | `input-dsf-vlog.txt`; with `DISPLAY` set CEF picked X11 by itself |

Under Wayland ozone, CEF ignores the `GetScreenInfo` scale factor: Chromium's
per-window-scaling block in `RenderWidgetHostViewBase::UpdateScreenInfo`
replaces it with the scale of the (null) native view, 1.0, whenever the
compositor offers `wp_fractional_scale_manager_v1`. Under X11 ozone the factor
is honored. So is it under Wayland ozone with
`--disable-features=WaylandFractionalScaleV1`: Chromium then never binds the
protocol, so it reports no per-window scaling (`results/niri-nofs-*`).

## niri runs (`results/niri-*`)

`SPIKE_NIRI_SCALE=S` makes `session.sh` nest niri (winit backend) inside the
private KWin session, filling KWin's output, with niri's output at scale `S`.
It also starts a rootless `Xwayland :57` (`SPIKE_X_DISPLAY` changes the
display) for X11 ozone, and `--spike-input-method-v2`, a scripted
`zwp_input_method_v2` client that writes the compositor's
`text_input_rectangle` for its popup to `im.log`. niri has no
xwayland-satellite here, so nothing bridges the X11 and Wayland clipboards.
`SPIKE_SNAP_CMD=grim` takes the screenshots. Run from the repository root:

```sh
SPIKE_NIRI_SCALE=1.5 spikes/cef-frame-path/session.sh 2560 1600 spikes/cef-frame-path/scenarios/niri-1.5.txt /var/tmp/out
```

| Directory | Scenarios | What differs |
|---|---|---|
| `niri-1.25`, `niri-1.5` | `niri-1.25.txt`, `niri-1.5.txt` | `x11-*`: `--ozone-platform=x11`; `wl-*`: Wayland ozone with the Vulkan switch |
| `niri-nofs-1.25`, `niri-nofs-1.5` | `niri-nofs-*.txt` | `wl-*` plus `--disable-features=WaylandFractionalScaleV1` |
| `niri-nofs-gpu-1.5` | `niri-nofs-igpu-1.5.txt`, `niri-nofs-vkigpu-1.5.txt`, `niri-nofs-nodcc-1.5.txt` | `--render-node-override` to the iGPU; `MESA_VK_DEVICE_SELECT` to the iGPU; `AMD_DEBUG=nodcc` without the Vulkan switch |

`first-paint.log` has each run's first frame (modifier, coded size) and
swapchain; `wayland-scale-override.log` has the Chromium lines that replace
the scale.

## Process model (`results/procmodel/`, item 3)

`src/bin/procmodel.rs` opens `PM_N` windowless cards on the URLs in
`pages/procmodel-urls.txt` (live sites), waits until all of them have loaded
and painted, hides the last `PM_HIDE` (`WasHidden`), closes the last
`PM_CLOSE` of those, then closes everything and calls `CefShutdown`. At each
step it sums `smaps_rollup` (PSS, USS, RSS, swap) and amdgpu `drm-memory-*`
fdinfo (both GPUs) per process role. Zygote children keep the zygote's command
line, so roles come from thread names. It also records seccomp mode and user
and pid namespaces. `PM_HELPER` is `self` (re-exec the main binary) or a
path: `src/bin/cef-helper.rs` is the separate helper, 370 KB stripped. It
needs `libcef.so` on its library path, so a product helper would carry an
`$ORIGIN` rpath. `PM_SANDBOX=1` turns the sandbox on; `PM_REINIT=1` calls
`CefInitialize` again after `CefShutdown`.

```sh
SPIKE_EXE=$PWD/target/release/procmodel ./session.sh 1920 1080 scenarios/procmodel.txt /var/tmp/out/pm
```

Every run used Wayland ozone, `--disable-features=WaylandFractionalScaleV1`,
the Vulkan switch, `--password-store=basic` and 1280x800 cards. One run per
configuration except the 5-card self and helper runs (two each). Values in
parentheses are the sandboxed run.

| Snapshot | Processes | PSS | USS | VRAM (both GPUs) |
|---|---|---|---|---|
| 1 card | 9 (10) | 493-516 MiB | 308-330 MiB | 44-54 MiB |
| 5 cards | 13 (14) | 663-694 MiB | 440-468 MiB | 92-97 MiB |
| 20 cards, all visible | 34 (37) | 2892 (3043) MiB | 2607 (2740) MiB | 620 (631) MiB |
| 20 cards, 10 hidden | 58 (57) | 2810 (2705) MiB | 2544 (2442) MiB | 251 (272) MiB |
| then 5 of the hidden closed | 58 (54) | 1960 (1956) MiB | 1696 (1700) MiB | 243 (256) MiB |

At 5 cards the browser process is 145-158 MiB PSS, the GPU process 59-66,
the network service 45-46, the zygotes about 30 and 8 renderers 382-408. At
20 cards renderers are 2.44-2.55 GiB. The snapshots are at least 10 s apart (22 s from visible to hidden) with
no control run, so page activity is mixed into each step: the renderer count
kept rising after every card had reported loaded (29-31 to 50-52). Hidden
cards painted nothing, and VRAM fell from about 625 to 250-270 MiB; PSS fell
82 MiB without the sandbox and 338 MiB with it. Closing five hidden cards
(the last five created; the spike does not record which URLs they were) was
followed by 750-860 MiB less renderer PSS. Nothing maps renderers to cards,
so per-card cost is not measured; these are heavy single-page sites.

- Helper: on Linux only the zygotes and utility processes are exec'd; the GPU
  process and every renderer fork from a zygote. So the choice costs a few
  execs per session, not one per card, and what self re-exec really adds is
  the app's image and any global initialization in every zygote and
  renderer. The spike can't show that, because both arms are small binaries;
  memory matched within noise (n=2 each). `cagents-ui` 0.2.4 (234 MB) runs
  `--version` in about 10 ms warm and 28 MB RSS (`reexec-cagents-ui.txt`), which
  only bounds the exec itself. macOS requires separate helper bundles anyway
  (below).
- Sandbox: works unprivileged on fw16, with no SUID `chrome-sandbox`, because
  unprivileged user namespaces are allowed there. Renderers run with seccomp
  filtering (all of them, except 2 of 47 in one snapshot) and their own user and pid namespaces; the GPU process and
  network service are not sandboxed. Ubuntu's AppArmor restriction on user
  namespaces and Flatpak are untested. Memory with and without it differs
  within run-to-run noise at n=1.
- Startup: first card first paint 1.1-1.9 s and load 1.2-1.9 s after
  creation. Restoring 20 cards at once: last first paint 4.0-4.8 s, last load
  6.4-8.4 s, all 20 loaded. These are mostly network time.
- Lifecycle: closing all cards took 63-1196 ms and `CefShutdown` 122-809 ms.
  Afterwards the zygotes were still alive and 2-7 exited children were
  unreaped. `CefInitialize` after `CefShutdown` dumps core (`pm1-reinit.err`),
  so CEF lives for the life of the process.

### Initialize stall (`results/procmodel/initstall/`)

`CefInitialize` took 200-550 ms in most runs and 2.4-7.1 s in others. The
browser main thread opens fw16's discrete GPU (Navi 33, `/dev/dri/renderD128`)
inside `CefInitialize`. When that GPU is runtime-suspended (after 5 s idle)
the open blocks while it resumes: 2.04 s in both traced runs
(`openat-dri.txt`) and 2.10-2.14 s from a shell, against 48-68 ms when active
(`dgpu-open.txt`). The untraced control in `dgpu-control/`
(`wrappers/procmodel-dgpu`, `scenarios/initstall-dgpu.txt`, alternating) gave:

| dGPU at launch | `CefInitialize` (5 runs) | First paint |
|---|---|---|
| suspended | 2.40, 2.41, 2.60, 2.67, 3.87 s | 1.35-4.47 s |
| held active by an open fd | 0.23, 0.29, 0.30, 0.38, 0.55 s | 1.13-1.43 s |

So a suspended dGPU accounts for about 2.3 s of the stall (median
difference); first paint also ran later (1.35-4.47 s against 1.13-1.43 s).
The first suspended run of a session took about 1.5 s more again (3.87 s
here, untraced), and the earlier 7.1 s run is larger still; that remainder is
not explained. The gdb sample (`sampled-init1.stack`, from
`wrappers/procmodel-stack`) shows the only thread in `open64` from
`libcef.so`. The wrappers go next to `procmodel` in `target/release` and run
as `SPIKE_EXE`. On hybrid-GPU laptops this means `CefInitialize` must not run
where it can block the first app frame, and rendering on the dGPU (as the
Vulkan switch does on fw16) keeps it awake while cards paint.

## macOS frame path (`../cef-osr-mac`, `results/mac/`)

A separate crate, built on the macbook (Apple M4, single GPU, macOS 26.6) with
CEF 158.0.6 `macos_aarch64`. `bundle.sh CEF_DIR OUT` lays out `pm.app` with
the framework and the five helper apps CEF requires (`pm Helper`, `(GPU)`,
`(Renderer)`, `(Plugin)`, `(Alerts)`); the bundle is 343 MB. The main binary
installs an `NSApplication` subclass implementing `CefAppProtocol` and runs
`CefRunMessageLoop` on the main thread; the product would need an external
message pump beside its own event loop instead. The sandbox is off.
`OnAcceleratedPaint` hands over an IOSurface. The spike wraps it in a Metal
texture, cached by IOSurface ID (CEF passes a new `IOSurfaceRef` for the same
surface every frame; `SPIKE_CACHE=0` wraps every frame), and blits it into one
of three textures of its own. It either waits for the blit in the callback
(sync) or returns at once while holding the surface's IOSurface use count
until the blit completes (async). Nothing is presented. One run per
configuration, with `--use-mock-keychain`.

```sh
SPIKE_DSF=2 SPIKE_ASYNC=1 SPIKE_URL=file://$PWD/pages/raf.html pm.app/Contents/MacOS/pm --use-mock-keychain
```

Every run got BGRA IOSurfaces at the full pixel size (2560x1600 at scale 2,
coded size equal) and no software paints. At 60 fps Chromium used a pool of
two surfaces, alternately; at 120 fps, two or three. From process start,
`CefInitialize` returned in 109-159 ms and the first paint came 75-130 ms
after creating the browser.

| Scale | Mode | Callback p50 / p99 | Blit (GPU) p50 | Submit to done p50 / p99 |
|---|---|---|---|---|
| 2 | sync | 1.79-1.80 / 2.10-2.14 ms | 1.01-1.02 ms | |
| 2 | sync, texture per frame | 3.46 / 4.07 ms | 1.03 ms | |
| 2 | async | 0.13 / 0.17-0.19 ms | 0.98-1.04 ms | 1.66-1.69 / 1.94-1.95 ms |
| 2 | async, 120 fps | 0.12 / 0.17 ms | 1.05 ms | 1.61 / 2.14 ms |
| 1 | sync | 1.19-1.23 / 1.33-1.41 ms | 0.35 ms | |
| 1 | async | 0.12-0.13 / 0.17 ms | 0.35-0.36 ms | 1.10-1.12 / 1.30 ms |

Paint intervals were 16.3-16.6 ms at the median and 24-25 ms at p99 at
60 fps: the frames come from CEF's windowless timer, not the display.

The use count is not backpressure. `SPIKE_HOLD_MS` keeps each surface in use
until at least that long after the blit is submitted (actual holds ran 2-4 ms
longer). Chromium kept its pool size and handed back surfaces we still
held: at 60 fps none at a 10 ms hold (14 ms actual), 5 of 481 frames at
20 ms, and 482-483 of 483 at 40 and 100 ms; at 120 fps 959 of 965 at 20 ms and
962 of 963 at 40 ms (`*-hold*-trace.csv`). The same surface came back after
23-27 ms at the earliest at 60 fps (33 ms median) and 10.5-16 ms at 120 fps,
depending on the pool size.
Chromium presumably starts rendering into a surface before it delivers it
again, so these intervals are upper bounds on the safe window. The source is
only guaranteed inside the callback, as CEF documents. In the unheld async
runs the blit completed within 1.4-2.6 ms of submission at worst, except one
5.6 ms outlier while scrolling, but nothing enforces that.
