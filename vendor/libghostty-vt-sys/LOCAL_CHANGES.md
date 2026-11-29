# libghostty-vt-sys 0.2.1

Source: crates.io release 0.2.1, SHA-256
`865fed12a8b2bba3507b3bccd0bef439e06ef1100e652fe6b71d132c41ee8db0`.
The upstream repository is [uzaaft/libghostty-rs](https://github.com/uzaaft/libghostty-rs/tree/46a9d2ac941ed600cf43c5e6299c8dfd1d3a1ef0).
The license is copied from that revision. The Ghostty revision selected by
the crate is unchanged.

- Always pass `-Dcpu=baseline` to Zig so distributable daemons run on CPUs
  with the target architecture's baseline features. Zig 0.15.2 honors this
  option with the native target, retaining native OS, ABI, and libc detection.
  Cross builds also keep the upstream explicit target.
- Watch the actual `build.rs` path for Cargo rebuilds in this checkout.
- Track checkout identity in both the compiled build script and its rerun
  inputs so a shared Cargo cache cannot reuse another checkout's build output.
