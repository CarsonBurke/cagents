//! Whether this computer has a network at all.

use std::{
    io::ErrorKind,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
};

/// Whether a provider may be reachable: false only where the computer has no
/// route out, as while its Wi-Fi is off. A route says nothing of what lies
/// beyond it, so asking the provider is what tells for certain. A test decides
/// for itself with [`OFFLINE`], whatever the network of the computer it runs on.
pub(in crate::host) fn may_connect() -> bool {
    #[cfg(test)]
    if OFFLINE.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    cfg!(test) || leads_out() || has_proxy()
}

/// Whether a proxy is set up, which a computer without a route out may still
/// reach on its own network.
fn has_proxy() -> bool {
    ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|proxy| !proxy.is_empty()))
}

/// Whether this computer has no network, for a test that runs in a process of
/// its own.
#[cfg(test)]
pub(super) static OFFLINE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Asks for a route to any address out there. Connecting a datagram socket
/// only looks one up, as a policy or a VPN has it, and sends nothing.
fn leads_out() -> bool {
    const FOUR: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
    const SIX: Ipv6Addr = Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111);
    let route = |from: SocketAddr, to: SocketAddr| {
        UdpSocket::bind(from).and_then(|socket| socket.connect(to))
    };
    // Any other failure says nothing of the network. One over IPv6 is only
    // that this computer has none.
    route((Ipv4Addr::UNSPECIFIED, 0).into(), (FOUR, 443).into()).map_or_else(
        |error| {
            !matches!(
                error.kind(),
                ErrorKind::NetworkUnreachable | ErrorKind::HostUnreachable | ErrorKind::NetworkDown
            )
        },
        |()| true,
    ) || route((Ipv6Addr::UNSPECIFIED, 0).into(), (SIX, 443).into()).is_ok()
}
