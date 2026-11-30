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
| `SPIKE_SNAP` | `1` takes a screenshot of the compositor output with spectacle |

The pages are in `pages/`. `video.html` needs a `clip.webm`, which is not
committed. Make it with:

```sh
ffmpeg -f lavfi -i testsrc2=size=1920x1080:rate=60:duration=10 -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -b:v 6M clip.webm
```

## Required Chromium switch

On Wayland ozone, CEF 158 never calls `OnAcceleratedPaint` by default. viz logs
`Unable to allocate frame for first frame capture: OOM?`. Passing
`--enable-features=Vulkan,DefaultANGLEVulkan,VulkanFromANGLE` makes it work.
All three features are needed: each alone and each pair were tested and
failed. Chromium still logs `'--ozone-platform=wayland' is not compatible with
Vulkan`, and chrome://gpu still reports Vulkan as disabled, so why this works
is not understood. `--ozone-platform=x11` under Xwayland works without the
switch, but it delivers `DRM_FORMAT_MOD_INVALID`.
