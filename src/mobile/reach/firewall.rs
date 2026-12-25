//! Whether ufw lets SSH in on an interface, read from its saved rules.
//!
//! ufw keeps each rule a person added as a `### tuple ###` comment in
//! `/etc/ufw/user.rules`, which, like its other configuration, every user
//! can read. A computer set up so that only Tailscale reaches SSH (allow on
//! `tailscale0`, drop everything else) would otherwise offer a phone LAN
//! addresses that silently time out.
//!
//! This reads the configuration, not the loaded rules, and knows only ufw:
//! with no readable ufw configuration, or ufw turned off, it reports nothing
//! as blocked. Other firewalls (firewalld, hand-written nftables) are not
//! read, so a phone may still fail to reach an address this doesn't flag.

use std::{fs, net::Ipv4Addr, path::Path};

/// ufw's input rules for IPv4, in the order they apply.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Ufw {
    rules: Vec<Rule>,
    /// What happens to a connection no rule matches.
    default_allows: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Rule {
    allow: bool,
    protocol: String,
    ports: String,
    destination: String,
    /// `None` when it can't be told which phones the rule is about.
    source: Option<Subnet>,
    /// `None` for every interface.
    interface: Option<String>,
}

/// Whether a phone gets in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    Allowed,
    Blocked,
    /// The rules treat some phones unlike others, by an address that isn't
    /// known before the phone connects.
    Depends,
}

/// Which of the phones that may connect a rule is about.
enum Phones {
    Every,
    Some,
    None,
}

/// IPv4 addresses that begin alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Subnet {
    address: u32,
    mask: u32,
}

impl Subnet {
    /// The network `address` is in.
    pub(crate) fn new(address: Ipv4Addr, mask: Ipv4Addr) -> Self {
        Self {
            address: address.into(),
            mask: mask.into(),
        }
    }

    /// `network` is an address or `ADDRESS/BITS`.
    fn parse(network: &str) -> Option<Self> {
        let (address, bits) = network.split_once('/').unwrap_or((network, "32"));
        let bits: u32 = bits.parse().ok()?;
        Some(Self {
            address: address.parse::<Ipv4Addr>().ok()?.into(),
            mask: u32::MAX.checked_shl(32 - bits.min(32)).unwrap_or(0),
        })
    }

    fn contains(self, address: Ipv4Addr) -> bool {
        self.covers(Self::new(address, Ipv4Addr::BROADCAST))
    }

    /// Whether every address of `other` is in this.
    fn covers(self, other: Self) -> bool {
        self.mask & other.mask == self.mask && self.overlaps(other)
    }

    /// Whether any address is in both.
    fn overlaps(self, other: Self) -> bool {
        (self.address ^ other.address) & self.mask & other.mask == 0
    }
}

impl Ufw {
    /// The rules in effect, or `None` when ufw is off or unreadable.
    pub(crate) fn read() -> Option<Self> {
        Self::read_from(Path::new("/etc"))
    }

    fn read_from(etc: &Path) -> Option<Self> {
        let enabled = fs::read_to_string(etc.join("ufw/ufw.conf")).ok()?;
        if setting(&enabled, "ENABLED")? != "yes" {
            return None;
        }
        let rules = fs::read_to_string(etc.join("ufw/user.rules")).ok()?;
        let defaults = fs::read_to_string(etc.join("default/ufw")).unwrap_or_default();
        Some(Self::parse(
            &rules,
            setting(&defaults, "DEFAULT_INPUT_POLICY").unwrap_or("DROP"),
        ))
    }

    fn parse(rules: &str, default_policy: &str) -> Self {
        Self {
            rules: rules.lines().filter_map(Rule::parse).collect(),
            default_allows: default_policy == "ACCEPT",
        }
    }

    /// Whether a TCP connection to `address`:`port` that a phone in `phones`
    /// makes, arriving on `interface`, gets in.
    pub(crate) fn access(
        &self,
        interface: &str,
        address: Ipv4Addr,
        port: u16,
        phones: Subnet,
    ) -> Access {
        // What the rules about only some of the phones do, in order, until one
        // decides for all that are left.
        let (mut some_allowed, mut some_blocked) = (false, false);
        let mut rest_allowed = self.default_allows;
        for rule in &self.rules {
            if !rule.matches(interface, address, port) {
                continue;
            }
            match rule.about(phones) {
                Phones::Every => {
                    rest_allowed = rule.allow;
                    break;
                }
                Phones::Some if rule.allow => some_allowed = true,
                Phones::Some => some_blocked = true,
                Phones::None => {}
            }
        }
        match rest_allowed {
            true if !some_blocked => Access::Allowed,
            false if !some_allowed => Access::Blocked,
            _ => Access::Depends,
        }
    }
}

impl Rule {
    /// A line such as
    /// `### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in_tailscale0`,
    /// or with application names
    /// `### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 OpenSSH - in`.
    fn parse(line: &str) -> Option<Self> {
        let words: Vec<&str> = line
            .strip_prefix("### tuple ###")?
            .split_whitespace()
            .collect();
        let (action, protocol, ports, destination) =
            (words.first()?, words.get(1)?, words.get(2)?, words.get(3)?);
        let (source_ports, source) = (words.get(4)?, words.get(5)?);
        // A route rule filters forwarded traffic, not traffic to this computer.
        if action.starts_with("route:") {
            return None;
        }
        let direction = words
            .iter()
            .skip(6)
            .find(|word| **word == "in" || **word == "out" || word.starts_with("in_"))?;
        let interface = match *direction {
            "in" => None,
            "out" => return None,
            direction => Some(direction.strip_prefix("in_")?.to_owned()),
        };
        let allow = match action.split('_').next()? {
            "allow" | "limit" => true,
            "deny" | "reject" => false,
            _ => return None,
        };
        Some(Self {
            allow,
            protocol: protocol.to_string(),
            ports: ports.to_string(),
            destination: destination.to_string(),
            // A phone connects from a port nobody knows beforehand either.
            source: (*source_ports == "any")
                .then(|| Subnet::parse(source))
                .flatten(),
            interface,
        })
    }

    fn matches(&self, interface: &str, address: Ipv4Addr, port: u16) -> bool {
        self.interface.as_deref().is_none_or(|own| own == interface)
            && matches!(self.protocol.as_str(), "any" | "tcp")
            && in_ports(&self.ports, port)
            && Subnet::parse(&self.destination).is_some_and(|network| network.contains(address))
    }

    /// Which of `phones` it is about, by where they connect from.
    fn about(&self, phones: Subnet) -> Phones {
        match self.source {
            Some(source) if source.covers(phones) => Phones::Every,
            // Keeping out addresses elsewhere, such as an attacker's, says
            // nothing of a phone here. Letting them in may: a phone's Wi-Fi
            // can be another network that is routed to this one.
            Some(source) if !self.allow && !source.overlaps(phones) => Phones::None,
            _ => Phones::Some,
        }
    }
}

/// `ports` is `any`, or numbers and `FIRST:LAST` ranges separated by commas.
fn in_ports(ports: &str, port: u16) -> bool {
    ports == "any"
        || ports.split(',').any(|part| match part.split_once(':') {
            Some((first, last)) => first
                .parse::<u16>()
                .ok()
                .zip(last.parse::<u16>().ok())
                .is_some_and(|(first, last)| (first..=last).contains(&port)),
            None => part.parse() == Ok(port),
        })
}

/// The value of `NAME=value` or `NAME="value"` in a shell-style file.
fn setting<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let value = line.trim().strip_prefix(name)?.strip_prefix('=')?;
        Some(value.trim().trim_matches('"'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 20);

    /// Access for the phones on the /24 network `address` is in.
    fn access(ufw: &Ufw, interface: &str, address: Ipv4Addr, port: u16) -> Access {
        let phones = Subnet::new(address, Ipv4Addr::new(255, 255, 255, 0));
        ufw.access(interface, address, port, phones)
    }

    /// Access over SSH on the LAN with `rules` and the default of a new ufw.
    fn on_the_lan(rules: &str) -> Access {
        access(&Ufw::parse(rules, "DROP"), "wlan0", LAN, 22)
    }

    #[test]
    fn ssh_allowed_only_on_tailscale_is_blocked_on_the_lan() {
        let rules = "\
*filter
### tuple ### allow tcp 8787 0.0.0.0/0 any 0.0.0.0/0 in
-A ufw-user-input -p tcp --dport 8787 -j ACCEPT
### tuple ### allow any 53 0.0.0.0/0 any 0.0.0.0/0 in
### tuple ### allow any any 0.0.0.0/0 any 0.0.0.0/0 in_tailscale0
### tuple ### route:allow any any 0.0.0.0/0 any 0.0.0.0/0 in_wlan0!out_tailscale0
";
        let ufw = Ufw::parse(rules, "DROP");
        let tailscale = Ipv4Addr::new(100, 101, 2, 3);
        assert_eq!(access(&ufw, "tailscale0", tailscale, 22), Access::Allowed);
        assert_eq!(access(&ufw, "wlan0", LAN, 22), Access::Blocked);
        assert_eq!(access(&ufw, "wlan0", LAN, 8787), Access::Allowed);
    }

    #[test]
    fn the_first_matching_rule_decides() {
        let rules = "\
### tuple ### deny tcp 22 0.0.0.0/0 any 0.0.0.0/0 in_eth0
### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 OpenSSH - in
";
        let ufw = Ufw::parse(rules, "DROP");
        assert_eq!(access(&ufw, "eth0", LAN, 22), Access::Blocked);
        assert_eq!(access(&ufw, "wlan0", LAN, 22), Access::Allowed);
    }

    #[test]
    fn a_rule_about_other_addresses_decides_nothing_for_a_phone_here() {
        const ALLOW: &str = "### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in";
        let after = |rule: &str| on_the_lan(&format!("### tuple ### {rule}\n{ALLOW}\n"));
        assert_eq!(
            after("deny any any 0.0.0.0/0 any 203.0.113.4 in"),
            Access::Allowed
        );
        assert_eq!(
            after("reject tcp 22 0.0.0.0/0 any 10.0.0.0/8 in"),
            Access::Allowed
        );
        // The phone is among these.
        assert_eq!(
            after("deny any any 0.0.0.0/0 any 192.168.1.0/24 in"),
            Access::Blocked
        );
        assert_eq!(
            after("deny any any 0.0.0.0/0 any 192.168.0.0/16 in"),
            Access::Blocked
        );
    }

    #[test]
    fn a_rule_about_some_of_the_phones_leaves_it_open() {
        const ALLOW: &str = "### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in";
        for rules in [
            // The phone may have this address, or be in this half.
            format!("### tuple ### deny any any 0.0.0.0/0 any 192.168.1.50 in\n{ALLOW}"),
            format!("### tuple ### deny any any 0.0.0.0/0 any 192.168.1.128/25 in\n{ALLOW}"),
            // Or only this one gets in, here or on a network routed to it.
            "### tuple ### allow tcp 22 0.0.0.0/0 any 192.168.1.50 in".into(),
            "### tuple ### allow tcp 22 0.0.0.0/0 any 10.0.0.5 in".into(),
            // By the port the phone happens to connect from.
            format!("### tuple ### deny tcp any 0.0.0.0/0 1024:40000 0.0.0.0/0 in\n{ALLOW}"),
        ] {
            assert_eq!(on_the_lan(&rules), Access::Depends, "{rules}");
        }
        // Alike in the end for every phone.
        assert_eq!(
            on_the_lan(&format!(
                "### tuple ### allow tcp 22 0.0.0.0/0 any 192.168.1.50 in\n{ALLOW}"
            )),
            Access::Allowed
        );
    }

    #[test]
    fn ports_ranges_destinations_and_the_default_policy() {
        let rules = "\
### tuple ### limit tcp 2000:2300,80 192.168.1.0/24 any 10.0.0.0/8 in comment=6c616e
### tuple ### allow udp 22 0.0.0.0/0 any 0.0.0.0/0 in
";
        let ufw = Ufw::parse(rules, "DROP");
        // Let in from 10.0.0.0/8, where a phone may or may not be.
        assert_eq!(access(&ufw, "eth0", LAN, 2222), Access::Depends);
        let elsewhere = Ipv4Addr::new(10, 0, 0, 2);
        assert_eq!(access(&ufw, "eth0", elsewhere, 2222), Access::Blocked);
        assert_eq!(
            access(&ufw, "eth0", LAN, 22),
            Access::Blocked,
            "a UDP rule leaves TCP dropped"
        );
        let open = Ufw::parse("", "ACCEPT");
        assert_eq!(access(&open, "eth0", LAN, 22), Access::Allowed);
    }

    #[test]
    fn ufw_turned_off_blocks_nothing() {
        let etc = tempfile::tempdir().unwrap();
        fs::create_dir_all(etc.path().join("ufw")).unwrap();
        fs::create_dir_all(etc.path().join("default")).unwrap();
        fs::write(etc.path().join("ufw/user.rules"), "").unwrap();
        fs::write(
            etc.path().join("default/ufw"),
            "DEFAULT_INPUT_POLICY=\"DROP\"\n",
        )
        .unwrap();
        fs::write(etc.path().join("ufw/ufw.conf"), "# comment\nENABLED=no\n").unwrap();
        assert_eq!(Ufw::read_from(etc.path()), None);
        fs::write(etc.path().join("ufw/ufw.conf"), "ENABLED=yes\n").unwrap();
        let ufw = Ufw::read_from(etc.path()).unwrap();
        assert_eq!(access(&ufw, "eth0", LAN, 22), Access::Blocked);
        assert_eq!(Ufw::read_from(&etc.path().join("missing")), None);
    }
}
