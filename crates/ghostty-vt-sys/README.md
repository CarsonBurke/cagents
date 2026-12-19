# ghostty-vt-sys

Raw bindings to [libghostty-vt](https://lib.ghostty.org/vt/)'s C ABI, and the
build script that links it. The `ghostty-vt` crate beside it is the safe layer
the terminal host uses; reach for these bindings only through its `ffi`
re-export.

## What the build does

`build.rs` builds libghostty-vt from Ghostty's release tarballs: the source and
its dependency tarball, at the version `upstream/SHA256SUMS` lists. It checks
both against that file before unpacking them, then runs `zig build` offline
(`--system` on the dependency tarball) for the baseline CPU, with only the
optional features the terminal calls (`FEATURES` in `build.rs`).

`upstream/SHA256SUMS` is Ghostty's signed checksum list.
`scripts/ghostty-vt-release verify` checks it against Ghostty's minisign key
and that both crates' versions name the same release; CI runs it through the
`libghostty-vt release pin` script contract.

The tarballs and the built library are cached outside Cargo's target directory:

| Path | Holds |
| --- | --- |
| `CACHE/archives/VERSION/` | the downloaded, verified tarballs |
| `CACHE/builds/KEY/` | the static library and headers for one build |
| `CACHE/zig-ZIGVERSION/` | Zig's global cache: its build runner and C objects |

`CACHE` is `$XDG_CACHE_HOME/cagents/ghostty-vt`, by default
`~/.cache/cagents/ghostty-vt`, and `~/Library/Caches/cagents/ghostty-vt` on
macOS. `KEY` hashes the tarballs' checksums, the Zig installation (its version,
and the executable and standard library `zig env` reports, so a version
manager's shim resolves to what it runs), the target, the optimization mode,
the feature list and the script's `RECIPE`. Every checkout, worktree, profile
and build slot on a machine shares one build, and Zig runs only when one of
those changes. Concurrent builds of one key wait for the first. A build unused
for 30 days is removed after another build. Each Cargo build copies the library
into its `OUT_DIR`, so removing the cache never breaks a link; it only costs a
rebuild.

Downloads and builds are written beside their final names (`NAME.partial`,
`KEY.staging`) and renamed into place once complete and checked, so the cache
never holds a partial file under a name the script reads. Removals go the other
way: a build is renamed out of its key's name before it is deleted. A failed
build removes what it wrote. What a killed one left is removed by the next
download of that archive, the next build of that key or the next prune, which
also removes a build missing its library or headers. A cached archive that no
longer matches `upstream/SHA256SUMS` is downloaded again.

The script asks `ZIG` (or `zig` on `PATH`) for `zig env` from the crate's
directory, then runs the executable it reports. A mise shim picks its version
from the working directory, and `zig build` runs in the unpacked release under
the target directory, so the shim there could fail or pick another Zig.

Cargo reruns the script when the Zig executable it used is replaced. Putting a
different Zig first on `PATH` takes effect at the script's next rerun; set
`ZIG` to switch immediately.

Zig has no jobserver client, so the script takes the jobserver tokens free when
it starts and passes their count to `zig build -j`.

## Environment

| Variable | Effect |
| --- | --- |
| `GHOSTTY_VT_SYSTEM` | `1` or `dynamic` links an installed `libghostty-vt` found by pkg-config, `static` links `libghostty-vt-static`; either must be at least the pinned minor release and of the same major version. Unset builds the pinned release. |
| `GHOSTTY_VT_ARCHIVE_DIR` | A directory holding the two tarballs, to build without network access. They are still checked. |
| `GHOSTTY_VT_CACHE_DIR` | Replaces `CACHE` above. |
| `GHOSTTY_VT_OPTIMIZE` | Zig's optimization mode for local and offloaded builds. Every Cargo profile defaults to `ReleaseFast`, as releases ship it. Set `ReleaseSafe` to enable Zig's runtime safety checks. |
| `ZIG` | The Zig executable; `zig` on `PATH` by default, the version `mise.toml` pins. |

With `CARGO_NET_OFFLINE=true` and no cached tarballs, the build fails and says
where to get them.

## Moving to another release

1. `scripts/ghostty-vt-release pin VERSION` downloads that release's checksum
   list and signature, verifies them and replaces `upstream/`.
2. Set `version` in this crate's and `ghostty-vt`'s `Cargo.toml` to `VERSION`,
   and refresh `Cargo.lock`.
3. Regenerate the bindings from the release's headers:

   ```sh
   mkdir -p /var/tmp/ghostty-vt-headers && tar -xzf \
     ~/.cache/cagents/ghostty-vt/archives/VERSION/libghostty-vt-VERSION.tar.gz \
     -C /var/tmp/ghostty-vt-headers
   scripts/cargo-gate run --locked -p ghostty-vt-sys --features bindgen-tool \
     --bin ghostty-vt-bindgen -- \
     /var/tmp/ghostty-vt-headers/libghostty-vt-VERSION/include \
     crates/ghostty-vt-sys/src/bindings.rs
   ```

   The tarball is in the cache once any build of the release has run. The tool
   strips each enum variant's prefix, its enum's name in SHOUTY_SNAKE_CASE
   unless `PREFIXES` in `tools/bindgen.rs` names another; a variant without its
   prefix fails the run until its enum is added there.
4. Bump Zig in `mise.toml` and the release builders if the release needs a
   newer one, then run `mise run check:host` and `mise run test:host`.
5. Update the cagentsd section of `packaging/THIRD-PARTY-NOTICES` from the
   release's `deps/libghostty-vt-third-party.json`: every entry whose `use` is
   `linked` and whose code the built library contains (`nm` the archive in
   the cache), with their versions and copyright lines, and the Unicode
   version uucode's tables come from. On a Zig bump, update the Zig line's
   version and check its license text.

1.x releases only add to the ABI, so bindings generated from 1.0 remain valid
against a later 1.x library linked through `GHOSTTY_VT_SYSTEM`.
