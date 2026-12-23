//! Translate OpenSSH process output at the carrier boundary.
use std::process::ExitStatus;

use super::{CarrierDiagnostics, Device, ForwardingDiagnostics, UnreachableReason, link};

/// SSH also exits 255 when a remote command is killed by a signal. Only
/// interpret it as a dial failure if the bridge never showed it was reached.
pub(super) fn ssh_exit_diagnostics(
    device: &Device,
    exit: ExitStatus,
    detail: &ForwardingDiagnostics,
    before_reach: bool,
) -> (Option<UnreachableReason>, String) {
    let unreachable = if before_reach && exit.code() == Some(255) {
        if device.peer().is_some() {
            Some(link::reason(&detail.tail))
        } else {
            ssh_reason(&detail.tail)
        }
        .map(UnreachableReason::Reported)
    } else {
        None
    };
    let host = CarrierDiagnostics::Ssh.peer_label(device);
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
/// command wrote its own last words, so only a line in SSH's words counts,
/// or one that such a line follows from what SSH connects through.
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
    /// How SSH ends when a ProxyCommand or ProxyJump makes its connection. It
    /// has no address for one, so this says only that the connection ended.
    /// What made the connection says why, just before.
    const PROXIED_END: &[&str] = &[
        "Connection closed by UNKNOWN port",
        "Connection reset by UNKNOWN port",
        "Connection to UNKNOWN port",
    ];
    /// Lines that come between that reason and the end without explaining it.
    const PASSED_OVER: &[&str] = &[
        "stdio forwarding failed",
        "kex_exchange_identification",
        "ssh_exchange_identification",
        "Warning:",
        "**",
    ];
    let starts = |line: &str, with: &[&str]| with.iter().any(|start| line.starts_with(start));
    let mut lines = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .rev();
    let mut line = lines.next()?;
    if starts(line, PROXIED_END) {
        // Each jump host on the way ends like this too.
        line = lines
            .find(|line| !starts(line, PROXIED_END) && !starts(line, PASSED_OVER))
            .unwrap_or(line);
    } else if !OWN.iter().any(|own| line.contains(own)) {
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
    fn a_connection_through_a_proxy_fails_for_the_proxys_reason() {
        const ENDED: &str = "Connection closed by UNKNOWN port 65535\r\n";
        for (before, reason) in [
            (
                "ssh: connect to host jump port 22: Connection refused\r\n",
                "connect to host jump port 22: Connection refused",
            ),
            (
                "channel 0: open failed: connect failed: No route to host\r\nstdio forwarding failed\r\n",
                "channel 0: open failed: connect failed: No route to host",
            ),
            (
                "tunnel: the computer is offline\nWarning: Permanently added 'studio' (ED25519) to the list of known hosts.\r\n",
                "tunnel: the computer is offline",
            ),
            (
                "channel 0: open failed: connect failed: Connection refused\r\nstdio forwarding failed\r\nkex_exchange_identification: Connection closed by remote host\r\n",
                "channel 0: open failed: connect failed: Connection refused",
            ),
            (
                "me@jump: Permission denied (publickey).\r\nkex_exchange_identification: Connection closed by remote host\r\n",
                "me@jump: Permission denied (publickey)",
            ),
            (
                "kex_exchange_identification: Connection closed by remote host\r\n",
                "Connection closed by UNKNOWN port 65535",
            ),
            ("", "Connection closed by UNKNOWN port 65535"),
        ] {
            assert_eq!(
                ssh_reason(&format!("{before}{ENDED}")).as_deref(),
                Some(reason)
            );
        }
        for (stderr, reason) in [
            // Through two jump hosts, each ends the same way.
            (
                "ssh: connect to host jump port 22: Connection refused\r\nConnection closed by UNKNOWN port 65535\r\nConnection closed by UNKNOWN port 65535\r\n",
                "connect to host jump port 22: Connection refused",
            ),
            // The proxy connected, but the device never answered.
            (
                "Connection timed out during banner exchange\r\nConnection to UNKNOWN port 65535 timed out\r\n",
                "Connection timed out during banner exchange",
            ),
            // SSH's last line already explains it.
            (
                "Authorized users only\nUnable to negotiate with UNKNOWN port 65535: no matching host key type found. Their offer: ssh-ed25519\r\n",
                "Unable to negotiate with UNKNOWN port 65535: no matching host key type found. Their offer: ssh-ed25519",
            ),
        ] {
            assert_eq!(ssh_reason(stderr).as_deref(), Some(reason));
        }
        // Without a proxy, an earlier warning is still not the cause.
        assert_eq!(
            ssh_reason("tunnel: slow\nConnection closed by 192.0.2.1 port 22").as_deref(),
            Some("Connection closed by 192.0.2.1 port 22")
        );
    }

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
