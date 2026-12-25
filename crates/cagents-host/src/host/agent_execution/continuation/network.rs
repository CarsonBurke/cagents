//! Whether this computer has a network at all.

/// Whether a provider may be reachable: false only where the computer has no
/// route out, as while its Wi-Fi is off. A route says nothing of what lies
/// beyond it, so asking the provider is what tells for certain. Where the
/// routes can't be read it may be.
pub(super) fn may_connect() -> bool {
    let read = |table| std::fs::read_to_string(table).ok();
    let four = read("/proc/net/route");
    // Absent where IPv6 is switched off.
    let six = read("/proc/net/ipv6_route").unwrap_or_default();
    four.is_none_or(|four| leads_out(&four) || leads_out_over_ipv6(&six))
}

const UP: u32 = 0x1;
const REJECTS: u32 = 0x200;

fn is_open(flags: &str) -> bool {
    u32::from_str_radix(flags, 16).is_ok_and(|flags| flags & UP != 0 && flags & REJECTS == 0)
}

/// Whether `table`, as `/proc/net/route` has it, has a route for addresses no
/// other is for. A VPN may have halved it, which leaves the first half.
fn leads_out(table: &str) -> bool {
    table.lines().skip(1).any(|line| {
        let mut fields = line.split_ascii_whitespace();
        let (interface, to) = (fields.next(), fields.next());
        let flags = fields.nth(1);
        interface != Some("lo") && to == Some("00000000") && flags.is_some_and(is_open)
    })
}

/// As [`leads_out`], for `/proc/net/ipv6_route`, which has no header and
/// always lists a route that refuses everything.
fn leads_out_over_ipv6(table: &str) -> bool {
    table.lines().any(|line| {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        let [to, .., flags, interface] = fields[..] else {
            return false;
        };
        interface != "lo" && to.bytes().all(|digit| digit == b'0') && is_open(flags)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str =
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n";

    #[test]
    fn only_a_route_out_may_reach_a_provider() {
        let bridge = "docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n";
        let wifi = "wlan0\t00000000\t0100A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n";
        let refused = "*\t00000000\t00000000\t0200\t0\t0\t0\t00000000\t0\t0\t0\n";
        assert!(!leads_out(""));
        assert!(!leads_out(HEADER));
        assert!(!leads_out(&format!("{HEADER}{bridge}{refused}")));
        assert!(leads_out(&format!("{HEADER}{bridge}{wifi}")));
    }

    #[test]
    fn the_route_that_refuses_everything_leads_nowhere() {
        let any = "0".repeat(32);
        let route = |flags: &str, interface: &str| {
            format!("{any} 00 {any} 00 {any} 00000400 00000001 00000000 {flags} {interface}\n")
        };
        assert!(!leads_out_over_ipv6(""));
        assert!(!leads_out_over_ipv6(&route("00200200", "lo")));
        assert!(leads_out_over_ipv6(&format!(
            "{}{}",
            route("00200200", "lo"),
            route("00450003", "wlan0")
        )));
    }
}
