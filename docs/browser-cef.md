# CEF browser panes

Browser panes are moving from Servo to Chromium, embedded through CEF
(issue #5557). Servo stays the default until CEF reaches parity; setting
`CAGENTS_BROWSER_ENGINE=cef` serves every browser pane in that process from
CEF instead. In development, `mise run dev:browser -- --cef` builds the CEF
browser host as well and sets the variable.

CEF works on Linux only so far. CEF panes render pages, resize, follow
navigation and history, and report their address, title and loading state.

**Clicking, scrolling and typing in a CEF pane don't work yet.** Navigate
with the address bar and the back, forward and reload buttons; the app says
so once, when the first CEF pane opens. Clipboard requests, file pickers
and cookie import are refused or dropped, and a page's popup becomes a
new-window request. A hibernated pane reopens at its last address but
without its back and forward history.

## How it works

The UI never links Chromium. `cagents-browser`, an executable beside
`cagents-ui`, is the CEF browser host. The UI starts it with the first CEF
pane and talks to it over a `SOCK_SEQPACKET` socket pair; the protocol is in
`crates/cagents-browser/src/protocol.rs`. The same executable runs each of
Chromium's subprocesses.

- The host renders every pane offscreen with GPU shared textures. For each
  frame, it copies the changed regions on the compositor's GPU with Vulkan
  into a pool of three DMA-BUFs it shares with the UI, then tells the UI
  which buffer to show.
- In the UI, one client thread serves every CEF pane. It imports the
  buffers through `zwp_linux_dmabuf_v1` on a Wayland queue of its own and
  attaches them to the pane's child surface, which is placed and clipped as
  a Servo pane's is. It returns each buffer to the host when the compositor
  releases it.
- That thread never waits on the host. It polls the host's socket, the
  compositor's connection and a wake the panes' mailboxes signal, and it
  queues requests while the socket is full. A stalled host stalls its panes'
  frames only.
- Pool sizes are rounded up to 128 pixels, so resizing a pane doesn't
  reallocate its buffers each time. A hidden pane gives its pool up.
- Chromium's own fractional-scale handling is off: the host takes each
  pane's scale from the UI, and the viewport maps physical pixels to the
  pane.
- Each cagents instance has its own CEF profile, `browser-cef` in its data
  directory, apart from Servo's.
- When the host exits, every open CEF pane shows that the browser stopped,
  and why when the host can tell: it couldn't start, its CEF runtime is
  missing, or it speaks another version's protocol. The next pane to open
  starts a new host.
- A pane whose frames can't be shown, because the desktop refuses the
  buffers or the GPU can't copy them, stops with that reason rather than
  staying blank.
- One message carries at most 64 KB. Addresses are cut to 16 KB, titles to
  2 KB, and a history list to 40 KB around its current entry, so a page
  with a megabyte-long address can't break the connection; an address
  typed longer than 16 KB isn't opened. The host dies with the UI's
  client thread, and the UI kills its process group if it doesn't exit
  within five seconds of being asked to stop.

The approved plan had CEF initialize on a thread of the UI process. It
runs in a separate host process instead. That way the UI's lanes never link
Chromium's 300 MB runtime, and Chromium's crashes, memory and graphics
stack stay out of the UI's process.

## Building

The `cef` lane builds the host: `mise run check:cef` and `mise run
test:cef`. It resolves no UI, Servo or daemon package, and every other lane
must not resolve `cef-dll-sys`; `mise run check:isolation` checks both.

`scripts/cef-dist ensure` prepares the pinned CEF distribution once per host
under `CEF_PATH`, by default `/var/tmp/cagents-cef`. It downloads the
archive, checks its pinned SHA-256 and strips the libraries. The vendored
`cef-dll-sys` runs it and links libcef where it lies; see
`vendor/cef-dll-sys/README.cagents.md`. The host finds the runtime through
`CAGENTS_CEF_RUNTIME`, then beside itself, then at the directory it was
built against. The build host and this computer use the same path, so the
development runner prepares the distribution here too before it starts the
host.

Packaging the runtime, the macOS bundle, input, the clipboard, the keyring
probe, the per-pane DevTools bridge for agents and removing Servo follow in
later phases of #5557.
