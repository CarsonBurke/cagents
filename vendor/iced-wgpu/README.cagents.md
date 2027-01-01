# Crisp SVG sampling patch

Source: `iced/wgpu` from [pop-os/libcosmic](https://github.com/pop-os/libcosmic/tree/caec74c2559924443f12fc6faf97a5bcefe6271d/iced/wgpu), revision `caec74c2559924443f12fc6faf97a5bcefe6271d`. The upstream MIT license is included. The manifest preserves the pinned dependency graph and feature defaults outside the upstream workspace.

The pinned renderer draws every SVG with the nearest-texel sampler and rounds each quad corner to the pixel grid on its own. An SVG is rasterized at `ceil(logical size × scale)` physical pixels, so:

- An upright icon whose physical size is fractional, such as 14 px at 125%, can be drawn into a quad one pixel smaller than its raster, depending on where it sits. Nearest sampling then skips a row or column of texels, and the icon looks jagged.
- A rotated SVG, such as the activity spinner, is resampled off the pixel grid with nearest sampling, which turns its antialiased edges into steps.

Upright vectors are now drawn from the physical pixel nearest their origin with exactly their raster's extent, so nearest sampling maps one texel to one pixel. Rotated vectors use the linear sampler without snapping. A tinted vector now gives its color to every texel, transparent ones included, so filtering does not blend black into its edges.

Raster images are unchanged. `an_upright_vector_covers_exactly_its_raster` covers the alignment; native zoomed crops at fractional scales cover the result. Remove this patch when the pinned upstream renderer samples SVGs equivalently.

The package is a member of the parent workspace, so that `mise run test:ui` and the main build run its tests against the application's own renderer crates and lockfile. Its warnings still count as a vendored crate's. Run them alone with the other contract packages:

```sh
mise run test:contracts -- -- an_upright_vector
```

# SVGs keep their whole drawing in the raster

Upstream scaled an SVG to its raster's longer side, or to its height when the raster is square, and truncated the drawing's size to whole units first. A drawing wider than tall in a square icon box, such as the 17x16 `utilities-terminal-symbolic` in the COSMIC theme, came out wider than its raster and lost its right edge, and the truncation could stretch one axis. `vector::fit` now draws the tree at the largest uniform scale that keeps all of it inside the raster, centred on whole pixels so grid-aligned edges stay crisp. A square drawing in a square raster is unchanged. `a_tree_stays_inside_its_raster_at_one_scale` covers it:

```sh
mise run test:contracts -- -- image::
```

iced_tiny_skia is not vendored, so the software fallback keeps upstream's scaling.

# Editor overscan (#2824)

The editor's text area iterates `Buffer::draw_runs` instead of `layout_runs`, so the lines in the overscan bands reach the glyph renderer. The clip still comes from the widget. iced_tiny_skia is not vendored, and the pinned copy draws `layout_runs`, so the software fallback draws no text in the bands. The selection regions, caret and the app's fade come from iced-graphics and the widget, so they still extend into the bands there, and a click in a band lands on a line that renderer did not draw.

# Reuse of unchanged text (#3564)

`text::State::prepare` keeps, for each text group it prepares, the group's text, clip bounds, transformation and the viewport resolution. When the next frame draws a group that matches at the same position in the frame, it asks the group's renderer to `reuse` its glyphs (vendor/cryoglyph/README.cagents.md) instead of preparing them again, and prepares them as before if that fails. Paragraphs, editors and raw buffers compare by identity, using `is_same_live` from vendor/iced-graphics: none is changed in place while a frame refers to it. Cached text compares by value, and a reused group keeps its shaped cached text with `Cache::keep` (vendor/iced-graphics), as preparing it would. A group that is not drawn again releases what it kept when the frame is trimmed.

`drawn_identity` in `crates/iced-contracts` covers the identity contract; `mise run test:contracts` runs it. A native run with an activity spinner over a long transcript covers the reuse itself.

# Spinning SVGs (#3581)

A `Svg` with a `spin` (see `vendor/iced-core/README.cagents.md`, "Animation
frames that only present") is rotated by `Spin::angle` at the instant the
renderer draws the frame, on top of its `rotation`. Every SVG in a frame
uses the same instant, so spinners stay in phase. A spinning SVG always uses
the filtered path for rotated vectors, even on the frame where its angle is
upright, so its edges do not change sampling once a turn. A window can then
present the same layers again for the next frame of the spin without drawing
its widgets.

# Presenting unchanged layers again (#3581)

`Renderer::draw` remembers what it last prepared its layers for: the physical
size, the scale factor, the color beneath them, the layer `Stack::revision`
(vendor/iced-graphics/README.cagents.md), how many times the text atlas,
which every window's renderer shares, had been trimmed, and how many background
raster-image uploads had landed in this renderer's image cache before the frame
prepared (`image::Cache::completed_uploads`). When a window presents
the same layers again for the same target, as it does for a frame that only
turns spinners, the renderer neither merges nor prepares them. It uploads only
the spinning SVGs, which have one instance buffer for all layers, and prepares
the custom primitives, which may expect that for each frame. Quads, meshes,
text and every other image render from what they uploaded last time.
Nothing is trimmed, since a trim would release glyphs and atlas entries the
retained layers still draw. Image layers therefore keep their instances
through a trim, clearing each one when it is next prepared, and clear the
layers a frame left unused. Another window's trim lets its next prepare evict
glyphs this window's layers draw, so it makes this window prepare in full on
its next frame, unless that draws no text (see the next section). Meshes are
projected onto the multisampled targets every window shares, so once another
has grown them, a window that is about to draw its meshes prepares in full too.
Single-tile RGBA images between 2 MiB and 16 MiB (at most 2048×2048,
matching `atlas::MAX_SIZE` and `TiledImage` tiles) upload synchronously into a
dedicated, right-sized texture via `queue.write_texture` so switching images
never flashes a blank frame waiting on the background worker,
`Renderer.staging_belt` never retains oversized chunks, and `trim()` frees the
texture immediately instead of growing the shared atlas. A finished background
raster upload (> 16 MiB or wider/taller than 2048) increments the renderer's
upload count, so a retained present that previously skipped the uploading image
prepares again and draws it (#3518).

`layer_revision` in `crates/iced-contracts` covers the revision,
`single_tile_raster_renders_on_first_frame_without_flash` covers the
synchronous dedicated-texture path, and
`large_raster_upload_notifies_and_renders_on_retained_present` in
`vendor/iced-wgpu` covers the background upload path:

```sh
mise run test:contracts -- -- image::cache::tests
```

iced_tiny_skia is not vendored, so the software fallback ignores `spin` and
draws every frame in full.

# Spinners turn over a picture of the window (#11625)

Drawing every layer again took more than half of such a frame's time, though
only a few hundred pixels of it differ from the last. `backdrop` keeps all that
stands still in a texture of the window's size, drawn once. A frame then takes
one pass, which copies the texture and draws the spinning SVGs, then what lies
above them, such as an open menu or the fade at the end of a list.
What lies above is left out of the texture in the pixels an SVG covers at any
angle, and drawn after it in only those. So every pixel is blended from the
same primitives in the same order as in a full draw, and comes out the same:
`a_backdrop_changes_no_pixel` compares the two on random scenes.

`plan` finds no way to do that, and every layer is drawn as before, where

- a layer has a custom primitive, which may look different in each frame;
- a mesh lies above a spinning SVG, since the meshes of a layer are smoothed
  together in a texture of their own;
- a filtered image lies above one in the same layer, whose images that stand
  still are drawn all together or not at all;
- spinning SVGs of two layers overlap.

The texture is drawn when layers are presented a second time, or right away if
the ones before them were, so new widgets after a frame that only turned
spinners take two passes: into the texture, and from it to the window. Layers
that change with every frame, as while scrolling, are drawn straight to the
window. The texture takes four bytes for each pixel of a window with a spinner,
and is given back once nothing turns in the window.

```sh
mise run test:contracts -- -- backdrop
```

# Presentation timing

`window::compositor::present` and `Renderer::present` mark the end of each
presentation stage with `iced_graphics::present::lap`: acquiring the surface
texture, preparing and rendering the layers, trimming caches after a full
draw, finishing the command encoder
(where wgpu encodes the passes it queued), submitting, and presenting the
texture, and `Renderer::render` reports how many layers, or pieces of them, it
draws (vendor/iced-graphics/README.cagents.md). Outside a timed
presentation a lap touches one thread-local cell and nothing else. Remove it with
the iced-graphics timing.

# Skipped meshes keep the index offset

`Layer::render` skips a mesh whose clip misses the layer's bounds, and
advanced its vertex and uniform offsets past it but not its index offset, so
every later mesh in that group drew with the indices of the mesh before it.
Skipping a mesh now advances the index offset as well. The pinned upstream
renderer has the same omission; drop this when it is fixed there.

# Multisampled meshes on OpenGL

Meshes are drawn into a multisampled attachment, resolved into a texture, and
that texture is blended onto the frame. wgpu's OpenGL backend resolves with a
framebuffer blit when the pass ends, and a blit only writes inside the scissor
the pass last set: that of its last mesh. So on OpenGL, the fallback on a
machine without a working Vulkan driver, every mesh of a layer but the last
vanished, and the rest of the resolve texture, which every window shares, kept
what earlier passes had resolved there. The blend then drew that again over
the whole window, and budget rings piled up as ghosts across the composer
footer and status bar. wgpu upstream still blits under the scissor.

A mesh pass now ends with its scissor on the whole layer, so the resolve
writes every pixel the layer's meshes could have drawn, and the blend is
scissored to the same layer. That also stops each mesh layer from blending a
texture the size of the window. The shared targets now only grow, to the
largest width and height any window needs: replacing them with one window's
size could make them narrower or shorter than another window.

Two tests render on an OpenGL adapter and are skipped without one:

```sh
mise run test:contracts -- -- triangle::tests
```

To see it in the app, start a native-evidence session with `WGPU_BACKEND=gl`.
The scissor before the pass ends can go once wgpu resolves the whole
attachment on OpenGL; the scissored blend and the growing targets are worth
keeping until the pinned renderer does the same.

## An opaque window presents an opaque surface (#7928)

The pinned compositor chose one alpha mode for every surface and preferred
`PostMultiplied`, so on Metal every window's `CAMetalLayer` was non-opaque
and WindowServer blended the whole window with what lay behind it on every
frame, even though cagents' macOS windows are opaque. A surface now records
its own alpha mode (`window::Surface`): `Opaque` when the platform reports
that the window is opaque and the adapter supports it, the compositor's
choice otherwise. Only macOS reports it, from the `NSWindow`'s `isOpaque`,
which winit clears only for a window created transparent; Wayland and X11
surfaces keep blending, which their rounded corners and shadows need. The
mode is chosen when the surface is created: nothing in cagents calls winit's
`set_transparent`, and a window made transparent later would need its surface
recreated. An opaque layer ignores alpha, so cagents clears its macOS windows
to the theme's background rather than libcosmic's transparent one
(`cagents_ui_kit::window_system::style`); a transparent clear would show black
wherever nothing is drawn over it. Remove this when the pinned compositor
chooses alpha per window.

# Only the display's Vulkan driver is loaded

Upstream lets the Vulkan loader open every installed driver except NVIDIA's,
though it then uses only the adapter the compositor displays with. On a machine
with Mesa's usual set that takes a few hundred milliseconds before the first
frame and keeps the other drivers mapped. `Compositor::request` now selects the
drivers of an AMD or Intel display device (`vulkan_drivers`) while it creates
the instance. Other devices, a GPU or drivers the user picks, and the fallback
for a display device no driver lists still load them all.

# Icons read no fonts

Upstream scanned the installed fonts before parsing the first SVG.
`vector::Cache` now does so before the first SVG that could have text.
`only_an_svg_with_text_reads_the_installed_fonts` covers it.

# A failing graphics device is reported

wgpu ends the application on an error nobody handles, and panics where memory
it could not map is written to, so a driver reset or a lack of video memory
closed every window. `window::compositor::Health` notes both, and presenting
answers `SurfaceError::DeviceLost`. A frame of a lost device is given back with
its texture destroyed: dropping it panics, as does dropping a surface that
still holds one. A screenshot of a lost device is transparent.

Only the first compositor picks which Vulkan drivers are loaded. That goes
through environment variables, which can't be changed safely once other
threads run. The tests in `window::compositor::tests` need an adapter, and are
skipped without one. Every test here that opens a device holds `gpu_test`, so
one runs at a time: the Vulkan loader calls a null function when two threads
ask it for its instance extensions at once, as creating a `wgpu::Instance`
does. Remove this when the pinned dependency reports a lost device.
