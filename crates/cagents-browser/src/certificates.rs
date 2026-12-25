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
    /// Its name, or its address.
    pub fn name(&self) -> &str {
        &self.host
    }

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
    /// The certificate, in DER, the person last let stand at each place.
    allowed: HashMap<Place, Vec<u8>>,
    /// Where it no longer stands, as they let another stand at the name.
    displaced: HashSet<Place>,
    /// Every certificate they let stand at any port of a name.
    accepted: HashMap<String, HashSet<Vec<u8>>>,
    /// The certificate Chromium has an exception of its own for, by name.
    recorded: HashMap<String, Vec<u8>>,
    /// Exceptions Chromium was asked to forget, until CEF's completion callback
    /// runs. Kept alongside `recorded` so subresources and navigations wait on
    /// Chromium's clear rather than racing it.
    clearing_recorded: HashMap<String, Vec<u8>>,
    /// How many `clear_certificate_exceptions` calls are still in flight.
    clearing: usize,
    /// Where a page was loaded again to ask, and nothing has asked since.
    again: HashSet<Place>,
}

impl Exceptions {
    /// Whether the person let `certificate` stand at `place`.
    pub fn allows(&self, place: &Place, certificate: &[u8]) -> bool {
        !self.displaced.contains(place)
            && self
                .allowed
                .get(place)
                .is_some_and(|allowed| allowed == certificate)
    }

    /// Whether the person let any certificate stand at `place`.
    pub fn known(&self, place: &Place) -> bool {
        self.allowed.contains_key(place)
    }

    /// Whether `certificate` isn't the one the person last let stand at
    /// `place`.
    pub fn changed(&self, place: &Place, certificate: &[u8]) -> bool {
        self.allowed
            .get(place)
            .is_some_and(|allowed| allowed != certificate)
    }

    /// Whether Chromium lets a page load more from `place`, where the person
    /// let a certificate stand: its own record still has that one.
    pub fn reaches(&self, place: &Place) -> bool {
        self.recorded
            .get(&place.host)
            .is_some_and(|recorded| self.allows(place, recorded))
    }

    /// The names at which the person let any certificate stand.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.accepted.keys().map(String::as_str)
    }

    /// Whether Chromium's record has to be cleared before it takes in
    /// `certificate` for `place`: it keeps one for each name, so that none
    /// lets a server pass that the person allowed another for.
    pub fn crowds(&self, place: &Place, certificate: &[u8]) -> bool {
        self.recorded
            .get(&place.host)
            .is_some_and(|recorded| recorded != certificate)
    }

    /// The person lets `certificate` stand at `place`, or did before:
    /// Chromium is about to record it. Another that stood at another port of
    /// the name, which Chromium has no room for, no longer does.
    pub fn allow(&mut self, place: Place, certificate: Vec<u8>) {
        self.displaced.extend(
            self.allowed
                .iter()
                .filter(|(at, allowed)| at.host == place.host && **allowed != certificate)
                .map(|(at, _)| at.clone()),
        );
        self.displaced.remove(&place);
        self.accepted
            .entry(place.host.clone())
            .or_default()
            .insert(certificate.clone());
        self.recorded
            .insert(place.host.clone(), certificate.clone());
        self.allowed.insert(place, certificate);
    }

    /// Whether Chromium would let the server at `url` pass with a
    /// certificate the person didn't let stand there.
    pub fn overreach(&self, url: &str) -> bool {
        if !self.recorded() {
            return false;
        }
        Place::of(url).is_some_and(|place| {
            self.recorded
                .get(&place.host)
                .is_some_and(|recorded| !self.allows(&place, recorded))
                || self
                    .clearing_recorded
                    .get(&place.host)
                    .is_some_and(|recorded| !self.allows(&place, recorded))
        })
    }

    /// Whether a main-frame navigation to `url` must wait for Chromium to
    /// finish clearing its certificate exceptions before contacting the server.
    pub fn waits_for_clear(&self, url: &str) -> bool {
        Place::of(url).is_some() && (self.clearing() || self.overreach(url))
    }

    /// Whether the server at `place`, whose page opened with `certificate`,
    /// passed though the person didn't let that stand there. Chromium lets
    /// one pass that can't be verified only as they accepted it for another
    /// port, or at an earlier time.
    pub fn slipped(&self, place: &Place, certificate: &[u8]) -> bool {
        !self.allows(place, certificate)
            && self
                .accepted
                .get(&place.host)
                .is_some_and(|accepted| accepted.contains(certificate))
    }

    /// Whether the page at `place`, which [`Self::slipped`], is to load again
    /// to ask. It isn't once that asked nothing, as it won't when the
    /// certificate has come to be trusted since it was accepted elsewhere.
    pub fn ask_again(&mut self, place: &Place) -> bool {
        self.again.insert(place.clone())
    }

    /// Chromium asks about the certificate of the server at `place`.
    pub fn asks(&mut self, place: &Place) {
        self.again.remove(place);
    }

    /// Whether Chromium has any exception on record, including one currently
    /// being cleared.
    pub fn recorded(&self) -> bool {
        !self.recorded.is_empty() || !self.clearing_recorded.is_empty()
    }

    /// Whether Chromium has an exception that hasn't yet been asked to clear.
    pub fn has_uncleared(&self) -> bool {
        !self.recorded.is_empty()
    }

    /// Whether a `clear_certificate_exceptions` call is currently in flight.
    pub fn clearing(&self) -> bool {
        self.clearing > 0
    }

    /// Records that a `clear_certificate_exceptions` call has been started and
    /// moves any currently recorded exceptions into the in-flight clear set.
    pub fn begin_clear(&mut self) {
        self.clearing_recorded.extend(self.recorded.drain());
        self.clearing += 1;
    }

    /// Records that one in-flight `clear_certificate_exceptions` call completed.
    /// Returns `true` once no clear remains in flight.
    pub fn finish_clear(&mut self) -> bool {
        self.clearing = self.clearing.saturating_sub(1);
        if self.clearing == 0 {
            self.clearing_recorded.clear();
            true
        } else {
            false
        }
    }

    /// Chromium's own exceptions were cleared synchronously (or on stop).
    pub fn cleared(&mut self) {
        self.recorded.clear();
        if self.clearing == 0 {
            self.clearing_recorded.clear();
        }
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

        assert!(exceptions.known(&place));
        assert!(!exceptions.known(&Place::of("https://localhost:8443/").unwrap()));
    }

    #[test]
    fn another_certificate_at_a_name_ends_what_stood_at_its_other_ports() {
        let mut exceptions = Exceptions::default();
        let [one, other, apart] = [
            "https://localhost:5173/",
            "https://localhost:8443/",
            "https://app.localhost:8443/",
        ]
        .map(|url| Place::of(url).unwrap());
        exceptions.allow(apart.clone(), b"first".to_vec());
        exceptions.allow(one.clone(), b"first".to_vec());
        assert!(exceptions.reaches(&one));
        // Until Chromium has it again, a page there loads nothing more.
        exceptions.cleared();
        assert!(!exceptions.reaches(&one));
        assert!(exceptions.allows(&one, b"first"));

        exceptions.allow(other.clone(), b"second".to_vec());
        assert!(exceptions.reaches(&other));
        assert!(!exceptions.reaches(&one));
        assert!(!exceptions.allows(&one, b"first"));
        // It is asked about again, though it is the one from before.
        assert!(!exceptions.changed(&one, b"first"));
        assert!(exceptions.changed(&one, b"second"));
        assert!(exceptions.slipped(&one, b"first"));
        assert!(exceptions.allows(&apart, b"first"));

        exceptions.cleared();
        exceptions.allow(one.clone(), b"first".to_vec());
        assert!(exceptions.reaches(&one));
        assert!(!exceptions.allows(&other, b"second"));
        let mut names: Vec<_> = exceptions.names().collect();
        names.sort_unstable();
        assert_eq!(names, ["app.localhost", "localhost"]);
    }

    #[test]
    fn a_certificate_accepted_for_one_port_doesnt_pass_at_another() {
        let mut exceptions = Exceptions::default();
        let [one, other] = ["https://localhost:5173/", "https://localhost:8443/"]
            .map(|url| Place::of(url).unwrap());
        for place in [&one, &other] {
            assert!(!exceptions.crowds(place, b"first"));
            exceptions.allow(place.clone(), b"first".to_vec());
        }
        assert!(!exceptions.overreach("https://localhost:5173/"));
        assert!(!exceptions.slipped(&one, b"first"));

        // Both servers' certificate changes, and one is asked about.
        assert!(exceptions.crowds(&one, b"second"));
        exceptions.cleared();
        exceptions.allow(one.clone(), b"second".to_vec());
        assert!(!exceptions.overreach("https://localhost:5173/"));
        assert!(exceptions.overreach("https://localhost:8443/"));
        assert!(exceptions.slipped(&other, b"second"));
        // The earlier one no longer stands where another took its place.
        assert!(exceptions.slipped(&one, b"first"));
        // One that was never accepted was verified, or it wouldn't open.
        assert!(!exceptions.slipped(&other, b"third"));

        // It asks again once, until something has asked.
        assert!(exceptions.ask_again(&other));
        assert!(!exceptions.ask_again(&other));
        assert!(exceptions.ask_again(&one));
        exceptions.asks(&other);
        assert!(exceptions.ask_again(&other));
    }

    #[test]
    fn in_flight_clear_holds_loopback_navigations_and_keeps_overreach_until_finished() {
        let mut exceptions = Exceptions::default();
        let one = Place::of("https://localhost:5173/").unwrap();
        let other = "https://localhost:8443/";

        // Startup clear with nothing recorded still holds loopback navigations
        // until CEF finishes clearing profile leftovers, without touching
        // public sites or refusing subresources.
        exceptions.begin_clear();
        assert!(exceptions.clearing());
        assert!(!exceptions.recorded());
        assert!(!exceptions.overreach(other));
        assert!(exceptions.waits_for_clear(other));
        assert!(!exceptions.waits_for_clear("https://example.test/"));
        assert!(exceptions.finish_clear());
        assert!(!exceptions.waits_for_clear(other));

        exceptions.allow(one.clone(), b"second".to_vec());
        assert!(exceptions.overreach(other));
        assert!(exceptions.waits_for_clear(other));
        assert!(exceptions.has_uncleared());

        // Starting a clear keeps `overreach` and `waits_for_clear` active until
        // the last in-flight clear completes, while `reaches` drops right away.
        exceptions.begin_clear();
        assert!(!exceptions.has_uncleared());
        assert!(!exceptions.reaches(&one));
        assert!(exceptions.recorded());
        assert!(exceptions.overreach(other));
        assert!(exceptions.waits_for_clear(other));

        // Overlapping clear stays held until both complete.
        exceptions.begin_clear();
        assert!(!exceptions.finish_clear());
        assert!(exceptions.overreach(other));
        assert!(exceptions.waits_for_clear(other));
        assert!(exceptions.finish_clear());
        assert!(!exceptions.recorded());
        assert!(!exceptions.overreach(other));
        assert!(!exceptions.waits_for_clear(other));
    }
}
