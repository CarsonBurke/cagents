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
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use backend::test_support;
#[cfg(target_os = "linux")]
pub use backend::{HostedScope, confirm_session_scope, in_session_scope};
pub use backend::{
    ProviderScope, enroll_current_process, enroll_dividing_holder, enroll_hosted_holder,
    warn_if_shared,
};

/// What ended processes in a cgroup because memory ran out.
// Only a Linux scope reports one; elsewhere callers still read the type.
#[cfg_attr(target_os = "macos", allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Killer {
    /// systemd-oomd, because the system's memory, swap or memory pressure
    /// passed its limits.
    Oomd,
    /// The kernel's OOM killer.
    Kernel,
}

/// A command that memory exhaustion stopped while its provider kept running.
#[cfg_attr(target_os = "macos", allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommandStop {
    pub killer: Killer,
    /// Processes ended, when the killer reports it.
    pub processes: Option<u64>,
}

/// Where the command sweeper reports each memory stop.
pub enum CommandStopReporter {
    /// Keep reports in this process and optionally wake its chat runtime.
    Local(Option<std::os::unix::net::UnixStream>),
    /// Give a separately owned chat the report without a control exchange.
    Holder(std::os::unix::net::UnixDatagram),
}
