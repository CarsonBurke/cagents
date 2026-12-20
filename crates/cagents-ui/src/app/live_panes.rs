//! The panes that keep what the daemon holds on screen current, as one
//! group: each schedules its next read on a one-shot timer from its
//! [`crate::live_read::LiveRead`], and they all catch up together when
//! something says what they show may have changed while nobody could read
//! it: the daemon answers again after an outage, the window's notification
//! connection comes back, or the computer wakes from sleep.
//!
//! Visibility gates each pane's timer and reads; the panes' own modules say
//! when they count as watched.
use super::*;

/// A pane that keeps itself current on its own schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum LivePane {
    /// The Candidates list, and the open candidate's page.
    Candidates,
    /// The Work pane's Agents view.
    Agents,
}

/// A pane's next read, as a timer's identity: kept state, so an unrelated
/// update does not restart it, and a new instant once the read it started
/// answers.
#[derive(Hash)]
struct Deadline {
    pane: LivePane,
    at: Instant,
}

fn deadline_stream(
    deadline: &Deadline,
) -> impl cosmic::iced::futures::Stream<Item = Message> + use<> {
    let (pane, at) = (deadline.pane, tokio::time::Instant::from_std(deadline.at));
    cosmic::iced::futures::stream::once(async move {
        tokio::time::sleep_until(at).await;
        match pane {
            LivePane::Candidates => Message::CandidatesUi(crate::candidates_ui::Action::Tick),
            LivePane::Agents => Message::AgentsUi(crate::agents_ui::Action::Due),
        }
    })
}

/// Wakes `pane` when its next read falls due at `at`: while a read is in
/// flight, the moment it is given up on, as its answer otherwise sets the
/// next; nothing when `at` is `None`.
pub(super) fn deadline(pane: LivePane, at: Option<Instant>) -> Subscription<Message> {
    at.map_or_else(Subscription::none, |at| {
        Subscription::run_with(Deadline { pane, at }, deadline_stream)
    })
}

impl Cagents {
    /// Owes every live pane a read, whatever its age or its wait after
    /// failures, and reads those on screen now. What they show may have
    /// changed while the daemon or the computer was away; a pane out of
    /// sight reads once it comes back into view.
    pub(super) fn live_panes_owed(&mut self) -> Task<Message> {
        if self.candidates_enabled() {
            self.candidates_ui.owe();
        }
        self.agents_ui.owe();
        Task::batch([self.candidates_caught_up(), self.agents_caught_up()])
    }

    /// Whether a live pane is on screen in a window someone can see.
    pub(super) fn live_panes_watched(&self) -> bool {
        self.candidates_watched() || self.agents_watched()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identities(subscription: Subscription<Message>) -> Vec<u64> {
        use cosmic::iced::advanced::subscription::{Hasher, Recipe, into_recipes};
        use std::hash::Hasher as _;

        into_recipes(subscription)
            .iter()
            .map(|recipe| {
                let mut hasher = Hasher::default();
                Recipe::hash(&**recipe, &mut hasher);
                hasher.finish()
            })
            .collect()
    }

    #[test]
    fn a_deadline_keeps_its_identity_until_it_moves() {
        let at = Instant::now() + Duration::from_secs(10);
        let first = identities(deadline(LivePane::Candidates, Some(at)));
        assert_eq!(first.len(), 1);
        assert_eq!(first, identities(deadline(LivePane::Candidates, Some(at))));
        assert_ne!(
            first,
            identities(deadline(
                LivePane::Candidates,
                Some(at + Duration::from_secs(1))
            ))
        );
        assert_ne!(first, identities(deadline(LivePane::Agents, Some(at))));
        assert!(identities(deadline(LivePane::Agents, None)).is_empty());
    }
}
