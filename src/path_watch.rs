//! Path-based notifications. On Linux, notify subscriptions share an inotify
//! queue and event thread. The platform watcher serves other systems as before.

#[cfg(not(target_os = "linux"))]
pub use notify::RecommendedWatcher as PathWatcher;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
pub use linux::PathWatcher;
