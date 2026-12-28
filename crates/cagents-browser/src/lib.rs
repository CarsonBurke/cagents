//! The CEF browser host and the protocol the UI speaks to it.
//!
//! The UI never links Chromium. When a browser pane uses the CEF engine, the
//! UI starts `cagents-browser`, this package's executable, and talks to it over
//! a Unix socket, which every window of an instance shares the host by. The host runs Chromium windowless, copies each frame it
//! paints into a DMA-BUF of its own, and passes those buffers' file
//! descriptors to the UI, which attaches them to the pane's Wayland
//! subsurface. Without its `engine` feature this package is only that
//! protocol, which the UI depends on. The transport, Unix sockets
//! carrying sealed memfds, is Linux's; elsewhere the protocol's types remain
//! for the UI to share.

pub mod agent;
#[cfg(feature = "engine")]
pub mod blitter_state;
#[cfg(any(feature = "engine", test))]
pub mod certificates;
#[cfg(any(feature = "engine", test))]
pub mod clients;
#[cfg(feature = "engine")]
pub mod clipboard;
pub mod cookies;
#[cfg(feature = "engine")]
pub mod drag;
pub mod frames;
#[cfg(feature = "engine")]
pub mod keyring;
#[cfg(feature = "engine")]
pub mod keys;
#[cfg(any(feature = "engine", test))]
pub mod patience;
#[cfg(feature = "engine")]
pub mod profile_state;
pub mod protocol;
#[cfg(target_os = "linux")]
pub mod rendezvous;
#[cfg(all(feature = "engine", target_os = "linux"))]
pub mod sandbox;
#[cfg(all(feature = "engine", target_os = "linux"))]
pub mod self_test;
pub mod snapshot;
pub mod touch;
#[cfg(target_os = "linux")]
pub mod transport;
pub mod zoom;
