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
