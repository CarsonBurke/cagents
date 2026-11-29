//! Give a process owner and its future descendants their own OOM selection unit.
//! On Linux, a verified user manager and unified cgroups let hosted launches
//! require session scope membership before the payload execs. The scope gives
//! detached descendants a hosted identity and an OOM selection boundary.
//!
//! Where these facilities are unavailable, hosts retain their existing launch
//! behavior. macOS has no cgroups and its memory killer ends whole processes.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(target_os = "macos")]
mod unsupported;
#[cfg(target_os = "macos")]
use unsupported as backend;

pub use backend::collect_empty_scopes;
#[cfg(test)]
pub(crate) use backend::tests;
#[cfg(target_os = "linux")]
pub(crate) use backend::{HostedScope, confirm_session_scope, in_session_scope};
pub(crate) use backend::{
    ProviderScope, enroll_current_process, enroll_dividing_holder, enroll_hosted_holder,
    warn_if_shared,
};

/// What ended processes in a cgroup because memory ran out.
// Only a Linux scope reports one; elsewhere callers still read the type.
#[cfg_attr(target_os = "macos", allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Killer {
    /// systemd-oomd, because the system's memory, swap or memory pressure
    /// passed its limits.
    Oomd,
    /// The kernel's OOM killer.
    Kernel,
}

/// A command that memory exhaustion stopped while its provider kept running.
#[cfg_attr(target_os = "macos", allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandStop {
    pub(crate) killer: Killer,
    /// Processes ended, when the killer reports it.
    pub(crate) processes: Option<u64>,
}
