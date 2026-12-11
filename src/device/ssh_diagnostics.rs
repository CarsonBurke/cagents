//! Translate OpenSSH process output at the carrier boundary.
use std::process::ExitStatus;

use super::{ForwardingDiagnostics, UnreachableReason};

/// SSH also exits 255 when a remote command is killed by a signal. Only
/// interpret it as a dial failure if the bridge never showed it was reached.
pub(super) fn ssh_exit_diagnostics(
    host: &str,
    exit: ExitStatus,
    detail: &ForwardingDiagnostics,
    before_reach: bool,
) -> (Option<UnreachableReason>, String) {
    let unreachable = if before_reach && exit.code() == Some(255) {
        ssh_reason(&detail.tail).map(UnreachableReason::Reported)
    } else {
        None
    };
    let diagnostic = if detail.text.is_empty() {
        format!("SSH to {host} exited {exit}")
    } else {
        format!("SSH to {host} exited {exit}: {}", detail.text)
    };
    (unreachable, diagnostic)
}

/// SSH's own complaint in what it wrote to stderr: its last line, without
/// the `ssh: ` it starts with. Warnings it printed first are not the cause.
/// SSH also exits 255 when the command it ran dies by a signal, after that
/// command wrote its own last words, so only a line in SSH's words counts.
pub(super) fn ssh_reason(stderr: &str) -> Option<String> {
    /// How OpenSSH words a failure to connect or log in, before any command
    /// runs on the device.
    const OWN: &[&str] = &[
        "ssh: ",
        "Permission denied",
        "Host key verification failed",
        "kex_exchange_identification",
        "ssh_exchange_identification",
        "Unable to negotiate with",
        "banner exchange",
        "Connection closed by",
        "Connection reset by",
        "Received disconnect from",
        "Too many authentication failures",
        "Bad owner or permissions",
        "Could not resolve hostname",
        "connect to host",
    ];
    let line = stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())?;
    if !OWN.iter().any(|own| line.contains(own)) {
        return None;
    }
    let reason = line.strip_prefix("ssh: ").unwrap_or(line);
    let reason = reason.trim_end_matches('.');
    if reason.is_empty() {
        return None;
    }
    let mut end = reason.len().min(300);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    Some(reason[..end].to_owned())
}

/// Whether SSH's `reason` says the device cannot be reached over the network
/// from this computer, which holds for every process that dials it: unlike a
/// refused login or a host key, which may depend on the dialling process's
/// agent or settings.
pub(super) fn network_failure(reason: &str) -> bool {
    const NETWORK: &[&str] = &[
        "Connection timed out",
        "Operation timed out",
        "Connection refused",
        "No route to host",
        "Network is unreachable",
        "Could not resolve hostname",
    ];
    NETWORK.iter().any(|network| reason.contains(network))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_network_failure_says_the_device_is_down_for_everyone() {
        for reason in [
            "connect to host studio port 22: Connection timed out",
            "connect to host studio port 22: Operation timed out",
            "connect to host studio port 22: Connection refused",
            "connect to host studio port 22: No route to host",
            "connect to host studio port 22: Network is unreachable",
            "Could not resolve hostname studio: Name or service not known",
        ] {
            assert!(network_failure(reason), "{reason}");
        }
        for reason in [
            "me@studio: Permission denied (publickey)",
            "Host key verification failed",
            "Bad owner or permissions on /home/me/.ssh/config",
            "Received disconnect from 192.0.2.1 port 22:2: Too many authentication failures",
        ] {
            assert!(!network_failure(reason), "{reason}");
        }
    }
}
