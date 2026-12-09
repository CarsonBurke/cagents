//! Which paired phones watch their notices live, as their mobile bridges
//! report with [`crate::terminal_ipc::named::PhoneWatching`], so push wake
//! leaves a phone that already sees them alone.
//!
//! A report belongs to the connection that sent it. It ends when that
//! connection closes, whether the bridge exited, crashed or lost its SSH
//! session, and when its lease runs out without renewal, which covers a
//! connection left open by a phone that silently lost its network.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use super::super::state::ClientId;
use crate::terminal_ipc::named::PHONE_WATCHING_LEASE;

/// How long a phone's last watch is remembered after it ended; push wake
/// asks only about the time since its previous pass.
const REMEMBER_ENDED: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
pub(in crate::host) struct PhoneWatch(Mutex<State>);

#[derive(Default)]
struct State {
    /// Each reporting connection's watching phone, with when it last renewed.
    connections: HashMap<ClientId, (String, Instant)>,
    /// When each phone's latest watch ended.
    ended: HashMap<String, Instant>,
}

impl State {
    fn end(&mut self, phone: String, at: Instant) {
        let latest = self.ended.entry(phone).or_insert(at);
        *latest = (*latest).max(at);
    }
}

/// Whether a phone watches now, or until when it last did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum Seen {
    Now,
    Until(Instant),
}

/// The phones' watches at one moment.
#[derive(Debug, Default)]
pub(in crate::host) struct Watching(HashMap<String, Seen>);

impl Watching {
    pub(in crate::host) fn is_watching(&self, phone: &str) -> bool {
        self.0.get(phone) == Some(&Seen::Now)
    }

    /// Whether the phone watched at any time from `since` on.
    pub(super) fn watched_since(&self, phone: &str, since: Instant) -> bool {
        match self.0.get(phone) {
            Some(Seen::Now) => true,
            Some(Seen::Until(ended)) => *ended >= since,
            None => false,
        }
    }

    #[cfg(test)]
    pub(super) fn of(phones: impl IntoIterator<Item = (&'static str, Seen)>) -> Self {
        Self(
            phones
                .into_iter()
                .map(|(phone, seen)| (phone.to_owned(), seen))
                .collect(),
        )
    }
}

impl PhoneWatch {
    /// `client` serves `phone`, which watches its notices or not.
    pub(in crate::host) fn report(&self, client: ClientId, phone: String, watching: bool) {
        let now = Instant::now();
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let previous = if watching {
            state.connections.insert(client, (phone, now))
        } else {
            state.connections.remove(&client)
        };
        if let Some((phone, renewed)) = previous {
            state.end(phone, now.min(renewed + PHONE_WATCHING_LEASE));
        }
    }

    /// `client` closed: whatever it reported ends.
    pub(in crate::host) fn forget(&self, client: ClientId) {
        let now = Instant::now();
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((phone, renewed)) = state.connections.remove(&client) {
            state.end(phone, now.min(renewed + PHONE_WATCHING_LEASE));
        }
    }

    pub(in crate::host) fn at(&self, now: Instant) -> Watching {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let expired: Vec<ClientId> = state
            .connections
            .iter()
            .filter(|(_, (_, renewed))| now >= *renewed + PHONE_WATCHING_LEASE)
            .map(|(client, _)| *client)
            .collect();
        for client in expired {
            if let Some((phone, renewed)) = state.connections.remove(&client) {
                state.end(phone, renewed + PHONE_WATCHING_LEASE);
            }
        }
        state
            .ended
            .retain(|_, ended| now.saturating_duration_since(*ended) < REMEMBER_ENDED);
        let mut watching: HashMap<String, Seen> = state
            .ended
            .iter()
            .map(|(phone, ended)| (phone.clone(), Seen::Until(*ended)))
            .collect();
        for (phone, _) in state.connections.values() {
            watching.insert(phone.clone(), Seen::Now);
        }
        Watching(watching)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watch_ends_with_its_connection_its_report_or_its_lease() {
        let watch = PhoneWatch::default();
        let start = Instant::now();
        watch.report(1, "SHA256:a".into(), true);
        watch.report(2, "SHA256:b".into(), true);
        watch.report(3, "SHA256:c".into(), true);
        let seen = watch.at(Instant::now());
        assert!(
            ["SHA256:a", "SHA256:b", "SHA256:c"]
                .iter()
                .all(|p| seen.is_watching(p))
        );

        // The bridge's connection closes: its phone stops watching at once.
        watch.forget(1);
        // Another bridge reports its phone stopped watching.
        watch.report(2, "SHA256:b".into(), false);
        let now = Instant::now();
        let seen = watch.at(now);
        assert!(!seen.is_watching("SHA256:a") && !seen.is_watching("SHA256:b"));
        assert!(seen.watched_since("SHA256:a", start));
        assert!(!seen.watched_since("SHA256:a", now + Duration::from_secs(1)));
        assert!(seen.is_watching("SHA256:c"));

        // A connection left open without renewal stops counting.
        let lapsed = start + PHONE_WATCHING_LEASE + Duration::from_secs(1);
        let seen = watch.at(lapsed);
        assert!(!seen.is_watching("SHA256:c"));
        assert!(seen.watched_since(
            "SHA256:c",
            start + PHONE_WATCHING_LEASE - Duration::from_secs(1)
        ));
        assert!(!watch.at(lapsed).watched_since("SHA256:never", start));
    }

    #[test]
    fn a_phone_watches_while_any_of_its_connections_does() {
        let watch = PhoneWatch::default();
        watch.report(1, "SHA256:a".into(), true);
        watch.report(2, "SHA256:a".into(), true);
        watch.forget(1);
        assert!(watch.at(Instant::now()).is_watching("SHA256:a"));
        watch.forget(2);
        assert!(!watch.at(Instant::now()).is_watching("SHA256:a"));
        // Forgetting an unknown connection changes nothing.
        watch.forget(7);
    }
}
