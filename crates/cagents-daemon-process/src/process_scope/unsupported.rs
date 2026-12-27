//! The backend for a system with no OOM selection unit to give, macOS.
//!
//! Every enrollment keeps the existing launch, as the Linux backend does
//! without an OS user manager, so no caller distinguishes the two. What is
//! lost is only what a scope adds: a memory kill ends a provider together
//! with its commands, and no command is reported as stopped for memory.
//! Ending the commands a force-stopped provider left behind belongs to
//! process ownership, not to this backend.
use std::{fs::File, io, os::fd::BorrowedFd};

use super::{CommandStop, CommandStopReporter, Killer};
use cagents::daemon::{PinnedProcess, holder_registry::Process};

/// A provider's OOM selection unit, which this system never gives: no value
/// exists, so each method is unreachable.
pub enum ProviderScope {}

impl ProviderScope {
    pub fn keep_commands_apart(
        &mut self,
        _root: &PinnedProcess,
        _kept: &[Process],
        _reporter: CommandStopReporter,
    ) -> io::Result<()> {
        match *self {}
    }

    pub fn provider_killer(&self) -> Option<Killer> {
        match *self {}
    }

    pub fn provider_directory(&self) -> BorrowedFd<'_> {
        match *self {}
    }

    pub fn provider_oomd_marked(_directory: &File) -> bool {
        false
    }

    pub fn reports_activity(&self) {
        match *self {}
    }

    pub fn poke(&self) {
        match *self {}
    }

    pub fn streamed(&self) {
        match *self {}
    }

    pub fn take_command_stops(&self) -> Vec<CommandStop> {
        match *self {}
    }

    pub fn keeps_commands_apart(&self) -> bool {
        match *self {}
    }

    pub fn end(&mut self) -> io::Result<()> {
        match *self {}
    }
}

pub fn enroll_current_process() -> io::Result<()> {
    Ok(())
}

pub fn enroll_hosted_holder() -> io::Result<()> {
    Ok(())
}

pub fn enroll_dividing_holder() -> io::Result<Option<ProviderScope>> {
    Ok(None)
}

/// No scopes exist to collect.
pub fn collect_empty_scopes() -> io::Result<usize> {
    Ok(0)
}

/// A provider always shares its commands' memory fate here, which is no
/// degradation to report.
pub fn warn_if_shared(_holder: u32, _root: u32) {}

/// Scope outcomes for tests of the owners that enroll their processes.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use std::{io, os::unix::process::ExitStatusExt, process::ExitStatus};

    /// Isolation is never available, so it is reported unqualified, as the
    /// Linux backend reports it without an OS user manager.
    pub fn assert_separate(_holder: u32, _root: u32) {
        eprintln!("scope isolation unqualified: no OOM selection unit on this system");
    }

    /// An enrollment failure as the Linux backend reports a refused request,
    /// for owners that test the launch path an enrollment error takes.
    pub fn rejected_scope_request() -> io::Result<()> {
        Err(io::Error::other(format!(
            "user scope request failed: {}",
            ExitStatus::from_raw(1 << 8)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::rejected_scope_request;
    use std::io;

    #[test]
    fn every_enrollment_keeps_the_existing_launch() {
        super::enroll_current_process().unwrap();
        super::enroll_hosted_holder().unwrap();
        assert!(super::enroll_dividing_holder().unwrap().is_none());
        assert_eq!(super::collect_empty_scopes().unwrap(), 0);
    }

    #[test]
    fn a_rejected_request_reads_as_the_linux_refusal() {
        let error = rejected_scope_request().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(
            error.to_string(),
            "user scope request failed: exit status: 1"
        );
    }
}
