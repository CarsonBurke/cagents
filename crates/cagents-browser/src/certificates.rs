//! The certificates the person let a server on this computer use though they
//! can't be verified, as a development server's own can't be.
//!
//! An exception is for one name, one port and one certificate, and lasts as
//! long as the host. Chromium keeps its own record, for a name and a
//! certificate on any port and in the profile, so this one decides, and
//! Chromium's is cleared wherever it would allow more.

use std::collections::{HashMap, HashSet};

/// A server on this computer's loopback that is spoken to over TLS.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    host: String,
    port: u16,
}

impl Place {
    /// Where `url`, as Chromium writes one, leads. Only the names Chromium
    /// itself takes to loopback, never asking DNS, and loopback addresses
    /// count: a public name may resolve to one today and elsewhere tomorrow.
    pub fn of(url: &str) -> Option<Self> {
        let (scheme, rest) = url.split_once("://")?;
        if !matches!(scheme, "https" | "wss") {
            return None;
        }
        let authority = &rest[..rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len())];
        let authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, authority)| authority);
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !port.contains(']') => (host, port.parse().ok()?),
            _ => (authority, 443),
        };
        let host = host.to_ascii_lowercase();
        let loopback = match host.strip_prefix('[') {
            Some(address) => address
                .strip_suffix(']')?
                .parse::<std::net::Ipv6Addr>()
                .is_ok_and(|address| address.is_loopback()),
            None => {
                host == "localhost"
                    || host.ends_with(".localhost")
                    || host
                        .parse::<std::net::Ipv4Addr>()
                        .is_ok_and(|address| address.is_loopback())
            }
        };
        loopback.then_some(Self { host, port })
    }
}

#[derive(Debug, Default)]
pub struct Exceptions {
    /// The certificate, in DER, the person let stand at each place.
    allowed: HashMap<Place, Vec<u8>>,
    /// The names Chromium has an exception of its own for.
    recorded: HashSet<String>,
}

impl Exceptions {
    /// Whether the person let `certificate` stand at `place`.
    pub fn allows(&self, place: &Place, certificate: &[u8]) -> bool {
        self.allowed
            .get(place)
            .is_some_and(|allowed| allowed == certificate)
    }

    /// The person lets `certificate` stand at `place`, or did before:
    /// Chromium is about to record it.
    pub fn allow(&mut self, place: Place, certificate: Vec<u8>) {
        self.recorded.insert(place.host.clone());
        self.allowed.insert(place, certificate);
    }

    /// Whether another certificate than `certificate` was let stand at
    /// `place`, which it no longer is.
    pub fn replaced(&mut self, place: &Place, certificate: &[u8]) -> bool {
        let replaced = self
            .allowed
            .get(place)
            .is_some_and(|allowed| allowed != certificate);
        if replaced {
            self.allowed.remove(place);
        }
        replaced
    }

    /// Whether Chromium may let the server at `url` pass on an exception
    /// made for another port.
    pub fn overreach(&self, url: &str) -> bool {
        !self.recorded.is_empty()
            && Place::of(url).is_some_and(|place| {
                self.recorded.contains(&place.host) && !self.allowed.contains_key(&place)
            })
    }

    /// Whether Chromium has any exception on record.
    pub fn recorded(&self) -> bool {
        !self.recorded.is_empty()
    }

    /// Chromium's own exceptions were cleared.
    pub fn cleared(&mut self) {
        self.recorded.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_server_on_this_computer_has_a_place() {
        for (url, host, port) in [
            ("https://localhost:5173/a?b#c", "localhost", 5173),
            ("https://localhost/", "localhost", 443),
            ("https://app.localhost:8443", "app.localhost", 8443),
            ("https://127.8.0.1:1/", "127.8.0.1", 1),
            ("https://[::1]:5173/", "[::1]", 5173),
            ("https://[::1]/", "[::1]", 443),
            ("wss://localhost:5173/", "localhost", 5173),
            ("https://me:pw@LOCALHOST:9/", "localhost", 9),
        ] {
            let place = Place {
                host: host.into(),
                port,
            };
            assert_eq!(Place::of(url), Some(place), "{url}");
        }
        for url in [
            "http://localhost:5173/",
            "https://example.test/",
            "https://localhost.example.test/",
            "https://notlocalhost/",
            "https://127.0.0.1.example.test/",
            "https://localhost@example.test/",
            "https://example.test\\@localhost/",
            "https://example.test/@localhost/",
            "https://10.0.0.1/",
            "https://0.0.0.0/",
            "https://[::ffff:127.0.0.1]/",
            "https://[::2]/",
            "https://localhost:port/",
            "data:text/html,https://localhost/",
        ] {
            assert_eq!(Place::of(url), None, "{url}");
        }
    }

    #[test]
    fn an_exception_is_for_one_port_and_one_certificate() {
        let mut exceptions = Exceptions::default();
        let place = Place::of("https://localhost:5173/").unwrap();
        assert!(!exceptions.overreach("https://localhost:5173/"));
        exceptions.allow(place.clone(), b"first".to_vec());
        assert!(exceptions.allows(&place, b"first"));
        assert!(!exceptions.allows(&place, b"second"));
        // Chromium's own record would let another port pass.
        assert!(!exceptions.overreach("https://localhost:5173/app.js"));
        assert!(exceptions.overreach("https://localhost:8443/"));
        assert!(!exceptions.overreach("https://app.localhost:8443/"));
        assert!(!exceptions.overreach("https://example.test/"));

        exceptions.cleared();
        assert!(!exceptions.overreach("https://localhost:8443/"));
        assert!(exceptions.allows(&place, b"first"));

        assert!(!exceptions.replaced(&place, b"first"));
        assert!(exceptions.replaced(&place, b"second"));
        assert!(!exceptions.allows(&place, b"first"));
    }
}
