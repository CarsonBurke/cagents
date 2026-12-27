//! Stop-cause attribution for the runtime actor and per-session stop-cause
//! caching for providers that persist stop markers on disk (`Claude`, `Codex`).

use super::super::stop_causes;
use crate::chat::{Event, StopCause};
use std::collections::HashMap;

/// A stop asked for, whose marker the provider has yet to draw.
struct PendingStop {
    by: StopCause,
    /// Whether the turn under way when it was asked has since ended (or had
    /// already settled when the stop arrived). A provider can stop a turn
    /// before it says the turn started, so a turn that starts after this one
    /// ended isn't the stop's, unless the provider had begun it before the
    /// stop reached it.
    turn_ended: bool,
}

/// Tracks the pending stop request and remembers attributed stop markers across
/// re-emitted transcript items for the lifetime of an actor.
#[derive(Default)]
pub(crate) struct StopAttribution {
    pending: Option<PendingStop>,
    causes: HashMap<String, StopCause>,
}

impl StopAttribution {
    /// Records an accepted stop command whose cause is `by`.
    ///
    /// When `currently_busy` is `false` (the turn had already settled before
    /// the stop arrived), `turn_ended` is marked immediately so the pending
    /// attribution can still match an immediate marker for the settled turn
    /// without staying armed across a later provider-started turn it can't
    /// reach (#11513).
    /// A stop with no attributed cause (`None`) clears any earlier pending
    /// stop so it cannot bleed into a later marker.
    pub(crate) fn note_stop(&mut self, by: Option<StopCause>, currently_busy: bool) {
        self.pending = by.map(|by| PendingStop {
            by,
            turn_ended: !currently_busy,
        });
    }

    /// Clears any pending stop when a new turn is started by a command.
    pub(crate) fn note_turn_started(&mut self) {
        self.pending = None;
    }

    /// Attributes unattributed stop markers in `events` using remembered
    /// causes or the pending stop, calling `remember` once when a pending stop
    /// is bound to a marker so the adapter can persist it.
    ///
    /// `reaches_turn` is the adapter's `stop_unconfirmed` once it has taken
    /// these events in: whether the stop can still end the turn they start.
    /// Between two turns of a Codex goal, the next can begin before the stop
    /// reaches the goal, and the stop then ends that one.
    pub(crate) fn attribute_events(
        &mut self,
        events: &mut [Event],
        reaches_turn: bool,
        mut remember: impl FnMut(&str, &StopCause),
    ) {
        for event in events {
            let item = match event {
                Event::Item(item) => item,
                Event::TurnSettled
                | Event::TurnFinished { .. }
                | Event::Status { busy: false, .. } => {
                    if let Some(pending) = &mut self.pending {
                        pending.turn_ended = true;
                    }
                    continue;
                }
                // A stop asked for an earlier turn, which ended without a
                // marker (or had already settled when asked), isn't a later
                // one's it can't reach. One asked while busy before the
                // provider said its turn started is still that turn's.
                Event::TurnStarted | Event::TurnAdopted => {
                    if !reaches_turn
                        && self
                            .pending
                            .as_ref()
                            .is_some_and(|pending| pending.turn_ended)
                    {
                        self.pending = None;
                    }
                    continue;
                }
                _ => continue,
            };
            if !crate::chat::is_unattributed_stop(item) {
                continue;
            }
            if let Some(cause) = self.causes.get(&item.id) {
                crate::chat::attribute_stop(item, cause);
            } else if let Some(PendingStop { by: cause, .. }) = self.pending.take() {
                crate::chat::attribute_stop(item, &cause);
                remember(&item.id, &cause);
                self.causes.insert(item.id.clone(), cause);
            }
        }
    }
}

/// Per-session cache of persisted stop causes loaded from [`stop_causes`],
/// refreshed automatically whenever the conversation/thread ID changes.
#[derive(Default)]
pub(crate) struct StopCauseCache {
    cached: Option<(String, stop_causes::Causes)>,
}

impl StopCauseCache {
    /// Returns the cached causes for `session_id` (or `""` when unknown),
    /// loading them via `load` on first read or whenever `session_id` changes.
    pub(crate) fn get_or_load(
        &mut self,
        session_id: Option<&str>,
        load: impl FnOnce(&str) -> stop_causes::Causes,
    ) -> &stop_causes::Causes {
        let key = session_id.unwrap_or_default();
        if self.cached.as_ref().is_none_or(|(read, _)| read != key) {
            let causes = load(key);
            self.cached = Some((key.to_owned(), causes));
        }
        &self.cached.get_or_insert_default().1
    }

    /// Persists `(marker, by)` for `session_id` via `save` and updates the
    /// in-memory cache if it currently holds `session_id`.
    pub(crate) fn remember(
        &mut self,
        session_id: Option<&str>,
        marker: &str,
        by: &StopCause,
        provider_label: &str,
        save: impl FnOnce(&str) -> std::io::Result<()>,
    ) {
        let Some(session_id) = session_id else {
            return;
        };
        if let Err(error) = save(session_id) {
            tracing::warn!(%error, "Cannot keep who stopped a {provider_label} turn");
        }
        if let Some((read, causes)) = &mut self.cached
            && read == session_id
        {
            causes.insert(marker.to_owned(), by.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{stop_cause, stopped_notice};

    #[test]
    fn late_stop_after_turn_settled_does_not_leak_onto_later_provider_started_turn() {
        let mut stops = StopAttribution::default();
        let lead = StopCause::agent("lead");
        // Turn already settled (`currently_busy = false`) when the late stop arrives.
        stops.note_stop(Some(lead.clone()), false);

        // Later, the provider starts a new turn on its own and stops it externally.
        let mut events = vec![
            Event::TurnStarted,
            Event::Item(stopped_notice("later-stop".into())),
        ];
        let mut remembered = Vec::new();
        stops.attribute_events(&mut events, false, |marker, cause| {
            remembered.push((marker.to_owned(), cause.clone()));
        });

        let Event::Item(item) = &events[1] else {
            panic!("expected stop item");
        };
        assert_eq!(stop_cause(&item.content), None);
        assert!(remembered.is_empty());

        // Same guarantee for an adopted turn.
        stops.note_stop(Some(lead), false);
        let mut adopted_events = vec![
            Event::TurnAdopted,
            Event::Item(stopped_notice("adopted-stop".into())),
        ];
        stops.attribute_events(&mut adopted_events, false, |marker, cause| {
            remembered.push((marker.to_owned(), cause.clone()));
        });
        let Event::Item(item) = &adopted_events[1] else {
            panic!("expected stop item");
        };
        assert_eq!(stop_cause(&item.content), None);
        assert!(remembered.is_empty());
    }

    #[test]
    fn held_stop_while_busy_survives_turn_started_and_remembers_marker() {
        let mut stops = StopAttribution::default();
        let lead = StopCause::agent("lead");
        stops.note_stop(Some(lead.clone()), true);

        let mut events = vec![
            Event::TurnStarted,
            Event::Item(stopped_notice("held-stop".into())),
        ];
        let mut remembered = Vec::new();
        stops.attribute_events(&mut events, false, |marker, cause| {
            remembered.push((marker.to_owned(), cause.clone()));
        });

        let Event::Item(item) = &events[1] else {
            panic!("expected stop item");
        };
        assert_eq!(stop_cause(&item.content), Some(lead.clone()));
        assert_eq!(remembered, [("held-stop".into(), lead.clone())]);

        // Re-emitting the same marker attributes it again from cache without re-persisting.
        let mut reread = vec![Event::Item(stopped_notice("held-stop".into()))];
        stops.attribute_events(&mut reread, false, |marker, cause| {
            remembered.push((marker.to_owned(), cause.clone()));
        });
        let Event::Item(item) = &reread[0] else {
            panic!("expected stop item");
        };
        assert_eq!(stop_cause(&item.content), Some(lead));
        assert_eq!(remembered.len(), 1);
    }

    #[test]
    fn stop_after_its_turn_ended_names_the_next_only_while_it_can_reach_it() {
        let lead = StopCause::agent("lead");
        for (busy, reaches_turn) in [(false, true), (false, false), (true, true), (true, false)] {
            let mut stops = StopAttribution::default();
            stops.note_stop(Some(lead.clone()), busy);
            stops.attribute_events(&mut [Event::TurnSettled], false, |_, _| {});
            stops.attribute_events(&mut [Event::TurnStarted], reaches_turn, |_, _| {});
            // The adapter has sent the stop by now, so nothing waits on it.
            let mut stopped = [Event::Item(stopped_notice("next".into()))];
            stops.attribute_events(&mut stopped, false, |_, _| {});
            let [Event::Item(item)] = &stopped else {
                panic!("expected stop item");
            };
            assert_eq!(
                stop_cause(&item.content),
                reaches_turn.then(|| lead.clone()),
                "busy {busy}, reaches {reaches_turn}"
            );
        }
    }

    #[test]
    fn stop_cause_cache_reloads_on_session_change_and_updates_in_place() {
        let mut cache = StopCauseCache::default();
        let mut loads = 0usize;

        let causes = cache.get_or_load(Some("s1"), |_| {
            loads += 1;
            let mut map = stop_causes::Causes::new();
            map.insert("m1".into(), StopCause::Person);
            map
        });
        assert_eq!(causes.get("m1"), Some(&StopCause::Person));
        assert_eq!(loads, 1);

        // Second read for same session hits cache.
        let causes = cache.get_or_load(Some("s1"), |_| {
            loads += 1;
            stop_causes::Causes::new()
        });
        assert_eq!(causes.len(), 1);
        assert_eq!(loads, 1);

        // Remembering updates the cached map in place for the active session.
        let lead = StopCause::agent("lead");
        cache.remember(Some("s1"), "m2", &lead, "Test", |_| Ok(()));
        let causes = cache.get_or_load(Some("s1"), |_| {
            loads += 1;
            stop_causes::Causes::new()
        });
        assert_eq!(causes.get("m2"), Some(&lead));
        assert_eq!(loads, 1);

        // Switching sessions reloads.
        let causes = cache.get_or_load(Some("s2"), |_| {
            loads += 1;
            stop_causes::Causes::new()
        });
        assert!(causes.is_empty());
        assert_eq!(loads, 2);
    }
}
