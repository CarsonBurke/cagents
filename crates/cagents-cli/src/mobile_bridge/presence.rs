//! Tells the daemon which paired phone this bridge serves and whether it
//! watches its notices, so the daemon doesn't wake a phone that sees them
//! live; see [`cagents::terminal::ipc::named::PhoneWatching`].
//!
//! The phone is known only once it proves its pairing key by registering
//! for push wake, which the app does on every connection. The report rides
//! the bridge's own daemon connection, so it ends when the bridge does, and
//! is renewed while the phone keeps talking, so a phone gone silent on a
//! connection SSH hasn't yet closed is woken again once its lease runs out.

use std::time::{Duration, Instant};

use cagents::{control::ControlClient, terminal::ipc::named::PHONE_WATCHING_LEASE};

/// How often a watch is renewed, well within its lease.
const RENEW: Duration = Duration::from_secs(PHONE_WATCHING_LEASE.as_secs() / 3);

#[derive(Default)]
pub(super) struct Presence {
    /// The phone that proved its pairing key on this connection.
    phone: Option<String>,
    /// What the daemon was last told, and when.
    reported: Option<(bool, Instant)>,
    /// The daemon can't take reports.
    unsupported: bool,
}

impl Presence {
    /// The phone proved it holds `phone`'s pairing key.
    pub(super) fn identified(&mut self, phone: &str) {
        if self.phone.as_deref() != Some(phone) {
            self.phone = Some(phone.to_owned());
            self.reported = None;
        }
    }

    /// Reports `watching` when it changed, or renews a watch about to lapse.
    pub(super) fn report(&mut self, control: &mut ControlClient, watching: bool, now: Instant) {
        if self.unsupported {
            return;
        }
        let Some(phone) = &self.phone else {
            return;
        };
        let due = match self.reported {
            Some((reported, at)) => {
                reported != watching || (watching && now.saturating_duration_since(at) >= RENEW)
            }
            // Not watching is what the daemon assumes.
            None => watching,
        };
        if !due {
            return;
        }
        match control.report_phone_watching(phone, watching) {
            Ok(false) => self.unsupported = true,
            // A refusal leaves the daemon waking the phone, which is safe;
            // it is tried again when renewal comes due rather than on every
            // line. A daemon that went away fails the phone's next request.
            Ok(true) | Err(_) => self.reported = Some((watching, now)),
        }
    }
}

#[cfg(test)]
#[path = "presence_tests.rs"]
mod tests;
