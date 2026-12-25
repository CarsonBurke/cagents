//! How a phone reaches this computer: its addresses, SSH server and host key,
//! read from the system. The desktop's phone menu shows it, and a computer
//! that lets a phone in for another answers with it.

use std::{
    ffi::CStr,
    fs,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use serde::Deserialize;

use super::pairing;

#[cfg(target_os = "macos")]
mod darwin;
mod firewall;

use firewall::{Access, Subnet};

/// How long `tailscale status` may take before it counts as not answering.
const TAILSCALE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tailscale {
    Connected {
        /// The MagicDNS name, when it has one.
        name: Option<String>,
        addresses: Vec<String>,
    },
    /// Installed, but not logged in or not running.
    NotConnected,
    NotInstalled,
}

/// How a phone reaches this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Network {
    pub name: String,
    pub user: String,
    pub port: u16,
    /// Whether an SSH server listens on `port`.
    pub listening: bool,
    pub host_key: Option<String>,
    pub tailscale: Tailscale,
    /// Private IPv4 addresses on physical interfaces, where the firewall
    /// doesn't block SSH.
    pub lan: Vec<String>,
    /// Those in `lan` where the firewall blocks SSH from some addresses, and
    /// a phone's may be one of them.
    pub maybe_blocked: Vec<String>,
    /// Addresses like those in `lan` that the firewall blocks SSH on.
    pub blocked: Vec<String>,
    /// Whether the firewall lets SSH in over Tailscale while it blocks the
    /// `blocked` addresses, as a computer set up to allow SSH only over
    /// Tailscale does.
    pub only_tailscale: bool,
}

impl Network {
    /// Addresses in the order a phone should try them: Tailscale first,
    /// since it works away from home too.
    pub fn hosts(&self) -> Vec<String> {
        let mut hosts = Vec::new();
        if let Tailscale::Connected { name, addresses } = &self.tailscale {
            hosts.extend(name.iter().cloned());
            hosts.extend(addresses.iter().cloned());
        }
        hosts.extend(self.lan.iter().cloned());
        hosts
    }

    /// Whether the firewall may keep a phone from every address it could use.
    pub fn may_be_blocked(&self) -> bool {
        let hosts = self.hosts();
        !hosts.is_empty() && hosts.iter().all(|host| self.maybe_blocked.contains(host))
    }

    pub fn connect(&self) -> pairing::Connect {
        pairing::Connect {
            name: self.name.clone(),
            user: self.user.clone(),
            port: self.port,
            host_key: self.host_key.clone(),
            hosts: self.hosts(),
        }
    }
}

/// How a phone reaches this computer, now.
pub fn network() -> Network {
    fixture::read().map_or_else(read_network, |fixture| fixture.network())
}

/// The fingerprint of the host key a phone pins this computer by.
pub fn own_host_key() -> Option<String> {
    match fixture::read() {
        Some(fixture) => fixture.host_key,
        None => host_key(Path::new(SSHD_CONFIG)),
    }
}

fn read_network() -> Network {
    let (port, listening) = ssh_port();
    let tailscale = tailscale();
    let interfaces = interface_addresses();
    let ufw = firewall::Ufw::read();
    let access = |interface: &str, address: Ipv4Addr, phones: Subnet| {
        ufw.as_ref().map_or(Access::Allowed, |ufw| {
            ufw.access(interface, address, port, phones)
        })
    };
    let (mut lan, mut maybe_blocked, mut blocked) = (Vec::new(), Vec::new(), Vec::new());
    for own in lan_addresses(&interfaces, &tailscale) {
        let address = own.address.to_string();
        match access(
            &own.interface,
            own.address,
            Subnet::new(own.address, own.mask),
        ) {
            Access::Allowed => lan.push(address),
            Access::Depends => {
                maybe_blocked.push(address.clone());
                lan.push(address);
            }
            Access::Blocked => blocked.push(address),
        }
    }
    let only_tailscale = !blocked.is_empty() && {
        // The Tailscale interface is the one holding its address; tailscale0
        // by default, and when it isn't connected.
        let address = match &tailscale {
            Tailscale::Connected { addresses, .. } => {
                addresses.iter().find_map(|address| address.parse().ok())
            }
            _ => None,
        }
        .unwrap_or(Ipv4Addr::new(100, 64, 0, 1));
        let interface = interfaces
            .iter()
            .find(|own| own.address == address)
            .map_or("tailscale0", |own| own.interface.as_str());
        // Tailscale gives every device an address in 100.64.0.0/10.
        let phones = Subnet::new(address, Ipv4Addr::new(255, 192, 0, 0));
        access(interface, address, phones) != Access::Blocked
    };
    Network {
        name: super::host_name().unwrap_or_else(|| "this computer".into()),
        user: user_name(),
        port,
        listening,
        host_key: host_key(Path::new(SSHD_CONFIG)),
        lan,
        maybe_blocked,
        blocked,
        only_tailscale,
        tailscale,
    }
}

fn user_name() -> String {
    // SAFETY: getpwuid returns a pointer into static storage or null; it is
    // read at once, on this thread.
    let name = unsafe {
        let entry = libc::getpwuid(libc::geteuid());
        (!entry.is_null() && !(*entry).pw_name.is_null()).then(|| {
            CStr::from_ptr((*entry).pw_name)
                .to_string_lossy()
                .into_owned()
        })
    };
    name.or_else(|| std::env::var("USER").ok())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// SSH server
// ---------------------------------------------------------------------------

const SSHD_CONFIG: &str = "/etc/ssh/sshd_config";

/// The fingerprint of sshd's Ed25519 host key: the first `HostKey` that is
/// one, or the default key when none is configured.
fn host_key(config: &Path) -> Option<String> {
    let configured = sshd_settings(config, "HostKey");
    let candidates = if configured.is_empty() {
        vec![PathBuf::from(pairing::HOST_KEY)]
    } else {
        configured
            .into_iter()
            .map(|private| PathBuf::from(format!("{private}.pub")))
            .collect()
    };
    candidates.iter().find_map(|public| {
        pairing::host_key(public)
            .ok()
            .filter(pairing::PublicKey::is_ed25519)
            .map(|key| key.fingerprint())
    })
}

/// The port sshd is configured for, and whether something listens there.
fn ssh_port() -> (u16, bool) {
    let configured = configured_ports(Path::new(SSHD_CONFIG));
    let listening = listening_ports();
    configured
        .iter()
        .find(|port| listening.contains(port))
        .map(|port| (*port, true))
        .unwrap_or((configured[0], false))
}

/// The `Port` lines of `config` and the files it includes, in order; 22
/// when there are none.
fn configured_ports(config: &Path) -> Vec<u16> {
    let mut ports: Vec<u16> = sshd_settings(config, "Port")
        .iter()
        .filter_map(|port| port.parse().ok())
        .collect();
    if ports.is_empty() {
        ports.push(22);
    }
    ports
}

/// The values of `wanted` in `config`, with the files it includes read
/// where they are included. Each file is read up to its first `Match`:
/// after it, that file's settings apply only to some connections.
fn sshd_settings(config: &Path, wanted: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut files = 0;
    read_sshd_settings(config, wanted, &mut values, &mut files);
    values
}

/// Adds `file`'s values of `wanted` to `values`, up to its first `Match`. As
/// for sshd, a `Match` in an included file ends with that file.
fn read_sshd_settings(file: &Path, wanted: &str, values: &mut Vec<String>, files: &mut usize) {
    // sshd refuses deeper nesting; this bounds a loop of includes.
    *files += 1;
    if *files > 64 {
        return;
    }
    let Ok(text) = fs::read_to_string(file) else {
        return;
    };
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let Some(keyword) = words.next().filter(|word| !word.starts_with('#')) else {
            continue;
        };
        if keyword.eq_ignore_ascii_case("Match") {
            return;
        }
        if keyword.eq_ignore_ascii_case(wanted) {
            values.extend(words.next().map(str::to_owned));
        } else if keyword.eq_ignore_ascii_case("Include") {
            for pattern in words {
                let pattern = if Path::new(pattern).is_absolute() {
                    PathBuf::from(pattern)
                } else {
                    Path::new("/etc/ssh").join(pattern)
                };
                let mut matched: Vec<PathBuf> = glob::glob(&pattern.to_string_lossy())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .collect();
                matched.sort();
                for included in matched {
                    read_sshd_settings(&included, wanted, values, files);
                }
            }
        }
    }
}

/// TCP ports something listens on, from `/proc/net/tcp` and `tcp6`.
#[cfg(target_os = "linux")]
fn listening_ports() -> Vec<u16> {
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|path| fs::read_to_string(path).ok())
        .flat_map(|table| {
            table
                .lines()
                .skip(1)
                .filter_map(|line| {
                    let fields: Vec<&str> = line.split_whitespace().collect();
                    // State 0A is LISTEN.
                    (fields.get(3) == Some(&"0A"))
                        .then(|| fields.get(1)?.rsplit_once(':'))
                        .flatten()
                        .and_then(|(_, port)| u16::from_str_radix(port, 16).ok())
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// TCP ports something listens on, from the kernel's connection table.
#[cfg(target_os = "macos")]
fn listening_ports() -> Vec<u16> {
    darwin::listening_ports()
}

// ---------------------------------------------------------------------------
// Addresses
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TailscaleStatus {
    backend_state: String,
    #[serde(rename = "Self")]
    this: Option<TailscaleSelf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TailscaleSelf {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(default)]
    tailscale_i_ps: Option<Vec<String>>,
}

fn tailscale() -> Tailscale {
    let Ok(mut child) = Command::new("tailscale")
        // The list of a large network's other computers could fill the pipe.
        .args(["status", "--json", "--peers=false"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Tailscale::NotInstalled;
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < TAILSCALE_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Tailscale::NotConnected;
            }
        }
    }
    let output = child
        .wait_with_output()
        .map(|output| output.stdout)
        .unwrap_or_default();
    parse_tailscale(&output)
}

fn parse_tailscale(output: &[u8]) -> Tailscale {
    let Ok(status) = serde_json::from_slice::<TailscaleStatus>(output) else {
        return Tailscale::NotConnected;
    };
    let Some(this) = status.this.filter(|_| status.backend_state == "Running") else {
        return Tailscale::NotConnected;
    };
    let mut addresses = this.tailscale_i_ps.unwrap_or_default();
    // IPv4 first: it is shorter to read and to fit in the code.
    addresses.sort_by_key(|address| address.contains(':'));
    addresses.truncate(1);
    let name = Some(this.dns_name.trim_end_matches('.').to_owned()).filter(|name| !name.is_empty());
    if name.is_none() && addresses.is_empty() {
        return Tailscale::NotConnected;
    }
    Tailscale::Connected { name, addresses }
}

/// An IPv4 address of this computer.
struct InterfaceAddress {
    interface: String,
    address: Ipv4Addr,
    /// Which of its bits name the network it is in; none when that isn't
    /// known.
    mask: Ipv4Addr,
}

/// Private IPv4 addresses on interfaces that are up and backed by hardware,
/// which leaves out container bridges and VPN tunnels a phone can't use.
fn lan_addresses<'a>(
    interfaces: &'a [InterfaceAddress],
    tailscale: &Tailscale,
) -> Vec<&'a InterfaceAddress> {
    let tailscale = match tailscale {
        Tailscale::Connected { addresses, .. } => addresses.clone(),
        _ => Vec::new(),
    };
    let hardware = hardware_interfaces();
    interfaces
        .iter()
        .filter(|own| {
            own.address.is_private()
                && !tailscale.contains(&own.address.to_string())
                && hardware(&own.interface)
        })
        .collect()
}

/// Whether an interface is backed by a device, as sysfs links it.
#[cfg(target_os = "linux")]
fn hardware_interfaces() -> impl Fn(&str) -> bool {
    |name| {
        Path::new("/sys/class/net")
            .join(name)
            .join("device")
            .exists()
    }
}

/// Whether an interface is Ethernet or Wi-Fi, as its link layer says.
#[cfg(target_os = "macos")]
fn hardware_interfaces() -> impl Fn(&str) -> bool {
    let hardware = darwin::hardware_interfaces();
    move |name| hardware.contains(name)
}

fn interface_addresses() -> Vec<InterfaceAddress> {
    let mut addresses = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a linked list that freeifaddrs
    // releases; each entry is read before that.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return addresses;
        }
        let mut entry = list;
        while !entry.is_null() {
            let interface = &*entry;
            entry = interface.ifa_next;
            let up = interface.ifa_flags & libc::IFF_UP as u32 != 0;
            let loopback = interface.ifa_flags & libc::IFF_LOOPBACK as u32 != 0;
            if !up
                || loopback
                || interface.ifa_addr.is_null()
                || i32::from((*interface.ifa_addr).sa_family) != libc::AF_INET
            {
                continue;
            }
            let ipv4 = |address: *const libc::sockaddr| {
                let address = &*(address as *const libc::sockaddr_in);
                Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr))
            };
            let mask = interface.ifa_netmask;
            let masked = !mask.is_null() && i32::from((*mask).sa_family) == libc::AF_INET;
            addresses.push(InterfaceAddress {
                interface: CStr::from_ptr(interface.ifa_name)
                    .to_string_lossy()
                    .into_owned(),
                address: ipv4(interface.ifa_addr),
                mask: if masked {
                    ipv4(mask)
                } else {
                    Ipv4Addr::UNSPECIFIED
                },
            });
        }
        libc::freeifaddrs(list);
    }
    addresses
}

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

/// A development fixture that stands in for the network, the SSH server and
/// the connected phones, so native evidence can show each state without a
/// phone, Tailscale or sshd. `authorized_keys` is still the fixture HOME's
/// own file.
///
/// It is compiled into debug builds only, and read only when `HOME` lies
/// inside a native-evidence task (an ancestor holds the task's
/// `.native-evidence` marker) and holds [`fixture::MARKER`], a JSON object
/// whose fields each replace one probe; see docs/fixtures.md.
pub mod fixture {
    use super::*;

    pub const MARKER: &str = ".cagents-fixture-mobile-host";

    #[derive(Deserialize, Default)]
    #[serde(default)]
    pub struct Fixture {
        name: Option<String>,
        user: Option<String>,
        port: Option<u16>,
        listening: Option<bool>,
        pub(super) host_key: Option<String>,
        /// `null` for installed but not connected; absent for not installed.
        #[serde(deserialize_with = "present")]
        tailscale: Option<Option<FixtureTailscale>>,
        pub lan: Vec<String>,
        /// Those in `lan` where the firewall blocks SSH from some addresses.
        maybe_blocked: Vec<String>,
        /// Network addresses the firewall blocks SSH on, while it allows SSH
        /// over Tailscale.
        blocked: Vec<String>,
        /// The phones' addresses; absent to find the phones really connected,
        /// as a fixture that a real phone pairs with does.
        pub connections: Option<Vec<String>>,
    }

    /// A field that is present, even as `null`, which `Option` alone would
    /// read as absent.
    fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
    where
        D: serde::Deserializer<'de>,
        T: Deserialize<'de>,
    {
        T::deserialize(deserializer).map(Some)
    }

    #[derive(Deserialize)]
    struct FixtureTailscale {
        name: Option<String>,
        #[serde(default)]
        addresses: Vec<String>,
    }

    impl Fixture {
        pub fn network(&self) -> Network {
            Network {
                name: self.name.clone().unwrap_or_else(|| "workstation".into()),
                user: self.user.clone().unwrap_or_else(user_name),
                port: self.port.unwrap_or(22),
                listening: self.listening.unwrap_or(true),
                host_key: self.host_key.clone(),
                tailscale: match &self.tailscale {
                    None => Tailscale::NotInstalled,
                    Some(None) => Tailscale::NotConnected,
                    Some(Some(tailscale)) => Tailscale::Connected {
                        name: tailscale.name.clone(),
                        addresses: tailscale.addresses.clone(),
                    },
                },
                lan: self.lan.clone(),
                maybe_blocked: self.maybe_blocked.clone(),
                only_tailscale: !self.blocked.is_empty(),
                blocked: self.blocked.clone(),
            }
        }
    }

    pub fn read() -> Option<Fixture> {
        if !cfg!(debug_assertions) {
            return None;
        }
        let home = std::env::var_os("HOME")?;
        let home = Path::new(&home).canonicalize().ok()?;
        if !home
            .ancestors()
            .skip(1)
            .any(|path| path.join(".native-evidence").is_file())
        {
            return None;
        }
        serde_json::from_slice(&fs::read(home.join(MARKER)).ok()?).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fixture_tells_tailscale_off_from_not_installed() {
        let tailscale = |json: &str| {
            serde_json::from_str::<fixture::Fixture>(json)
                .unwrap()
                .network()
                .tailscale
        };
        assert_eq!(tailscale(r#"{"tailscale":null}"#), Tailscale::NotConnected);
        assert_eq!(tailscale("{}"), Tailscale::NotInstalled);
        assert_eq!(
            tailscale(r#"{"tailscale":{"name":"box.ts.net","addresses":["100.1.2.3"]}}"#),
            Tailscale::Connected {
                name: Some("box.ts.net".into()),
                addresses: vec!["100.1.2.3".into()],
            }
        );
    }

    #[test]
    fn tailscale_counts_only_when_running() {
        let running = br#"{"BackendState":"Running","Self":{"DNSName":"box.tail1.ts.net.","TailscaleIPs":["fd7a:115c:a1e0::1","100.101.1.2"]}}"#;
        assert_eq!(
            parse_tailscale(running),
            Tailscale::Connected {
                name: Some("box.tail1.ts.net".into()),
                addresses: vec!["100.101.1.2".into()],
            }
        );
        let logged_out =
            br#"{"BackendState":"NeedsLogin","Self":{"DNSName":"","TailscaleIPs":null}}"#;
        assert_eq!(parse_tailscale(logged_out), Tailscale::NotConnected);
        assert_eq!(parse_tailscale(b"garbage"), Tailscale::NotConnected);
    }

    #[test]
    fn sshd_ports_follow_includes_and_stop_at_match() {
        let root = tempfile::tempdir().unwrap();
        let included = root.path().join("conf.d");
        fs::create_dir(&included).unwrap();
        // A `Match` ends with its file, for the next one and for the rest of
        // the file that includes them.
        fs::write(
            included.join("05-match.conf"),
            "Match User nobody\nPort 4444\n",
        )
        .unwrap();
        fs::write(included.join("10-port.conf"), "Port 2222\n").unwrap();
        let config = root.path().join("sshd_config");
        fs::write(
            &config,
            format!(
                "# Port 1\nInclude {}/*.conf\nport 22\nMatch User other\nPort 3333\n",
                included.display()
            ),
        )
        .unwrap();
        assert_eq!(configured_ports(&config), [2222, 22]);
        assert_eq!(configured_ports(&root.path().join("missing")), [22]);
    }

    #[test]
    fn the_host_key_is_the_configured_ed25519_one() {
        let root = tempfile::tempdir().unwrap();
        let rsa = root.path().join("rsa_key");
        let ed25519 = root.path().join("ed25519_key");
        fs::write(
            rsa.with_extension("pub"),
            "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQ host\n",
        )
        .unwrap();
        let key = pairing::PublicKey::ed25519(&[3; 32]);
        fs::write(
            root.path().join("ed25519_key.pub"),
            format!("{} root@host\n", key.openssh()),
        )
        .unwrap();
        let config = root.path().join("sshd_config");
        fs::write(
            &config,
            format!("HostKey {}\nHostKey {}\n", rsa.display(), ed25519.display()),
        )
        .unwrap();
        assert_eq!(host_key(&config), Some(key.fingerprint()));
        fs::write(&config, format!("HostKey {}\n", rsa.display())).unwrap();
        assert_eq!(host_key(&config), None);
    }

    #[test]
    fn hosts_put_tailscale_first() {
        let mut network = Network {
            name: "box".into(),
            user: "a".into(),
            port: 22,
            listening: true,
            host_key: None,
            tailscale: Tailscale::Connected {
                name: Some("box.ts.net".into()),
                addresses: vec!["100.1.2.3".into()],
            },
            lan: vec!["10.0.0.2".into()],
            maybe_blocked: vec!["10.0.0.2".into()],
            blocked: vec!["192.168.1.20".into()],
            only_tailscale: true,
        };
        assert_eq!(network.hosts(), ["box.ts.net", "100.1.2.3", "10.0.0.2"]);
        assert!(!network.may_be_blocked(), "Tailscale is a way in");
        network.tailscale = Tailscale::NotConnected;
        assert!(network.may_be_blocked());
        network.lan.push("10.0.1.2".into());
        assert!(!network.may_be_blocked(), "and so is another address");
        network.lan.clear();
        assert!(!network.may_be_blocked(), "there is no way in to block");
    }
}
