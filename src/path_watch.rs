//! Nonrecursive path subscriptions share one Linux inotify queue and event
//! thread. Recursive repository coverage has its own watcher so its directory
//! walks and bursts cannot delay these subscriptions. Other platforms use
//! their recommended native watcher.

#[cfg(not(target_os = "linux"))]
pub use notify::RecommendedWatcher as PathWatcher;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
pub use linux::PathWatcher;
