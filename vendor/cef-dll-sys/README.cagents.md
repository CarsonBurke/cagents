# cef-dll-sys: link the distribution cagents pins, in place

Source: `cef-dll-sys` 158.0.0+158.0.6 from crates.io, from
[tauri-apps/cef-rs](https://github.com/tauri-apps/cef-rs). Upstream's MIT
license is included; the crate is also offered under Apache-2.0.

Only `cagents-browser` with its `engine` feature links it; see
`docs/browser-cef.md`.

## The build script

Upstream's build script finds CEF through `CEF_PATH` and, when the directory
is missing, downloads the distribution itself, checked only against the SHA-1
the CEF build index lists. It then copies the whole runtime, about 377 MB
stripped and 1.5 GB as shipped, next to the target directory's executables.
On a build host with several build slots and profiles, that is gigabytes of
copies, and two slots that miss the cache at once race to download into the
same directory without a lock.

`build.rs` is rewritten to:

- run `scripts/cef-dist ensure`, which prepares the distribution once per host
  under a lock: it downloads the archive, checks the SHA-256 pinned in that
  script, strips debug information from the libraries and renames the result
  into `$CEF_PATH/<version>/cef_linux_<arch>/`;
- refuse a prepared directory whose version differs from this crate's build
  metadata, so the script's pin and this crate's version move together;
- link libcef where it lies and copy nothing. `cagents-browser` reads the
  directory from the `CEF_DIR` metadata to find libcef at run time;
- watch `CAGENTS_CHECKOUT_ROOT` first, as the other vendored build scripts
  do, so a cached build is never reused from another checkout;
- build for Linux only. On Linux the Rust bindings call CEF's C API, so
  upstream builds no C++ wrapper there either, and the CMake, cc and
  download-cef build dependencies go away.

The Windows, 32-bit ARM and macOS bindings are removed with the platforms the
script no longer builds for, and so are upstream's tests, which need a
distribution in `OUT_DIR`. The macOS work restores the macOS bindings and
upstream's wrapper build for that platform.

## Updating

Bump the `cef` crate in `crates/cagents-browser/Cargo.toml`, replace this
directory with the matching `cef-dll-sys` release, and reapply the build
script and the removals above. Then change `VERSION`, `ARCHIVE` and `SHA256`
in `scripts/cef-dist` to the same CEF version; `scripts/cef-dist pin` prints
the new archive's SHA-256.
