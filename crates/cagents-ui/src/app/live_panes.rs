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

/// Window during which a `HostDisconnected` arriving right after
/// `DaemonHealth(Responsive)` is treated as the lagged disconnect from that
/// same outage rather than a fresh disconnect.
const LAGGED_DISCONNECT_WINDOW: Duration = Duration::from_secs(5);

/// Shared recovery state for live panes so a single outage or disconnect owes
/// one catch-up read when the daemon or notification stream returns, rather
/// than reading twice (once for `DaemonHealth` and once for `HostBound`) or
/// defeating backoff during a reconnect loop.
#[derive(Default)]
pub(super) struct State {
    recovery_owed: bool,
    /// When `DaemonHealth(Responsive)` actually consumed `recovery_owed` while
    /// the old notification watch was still bound, absorb a lagged
    /// `HostDisconnected` arriving within `LAGGED_DISCONNECT_WINDOW` so the
    /// watch's subsequent `HostBound` does not trigger a duplicate catch-up
    /// read.
    absorb_lagged_disconnect_until: Option<Instant>,
}

impl State {
    pub(super) fn mark_disconnected(&mut self) {
        self.recovery_owed = true;
        self.absorb_lagged_disconnect_until = None;
    }

    pub(super) fn note_host_disconnected(&mut self, now: Instant) {
        if self
            .absorb_lagged_disconnect_until
            .take()
            .is_some_and(|until| now < until)
        {
            return;
        }
        self.recovery_owed = true;
    }

    /// Consumes `recovery_owed` when `DaemonHealth` turns responsive. Arms the
    /// bounded lagged-disconnect absorption only when this call actually
    /// performed the recovery while the notification stream was still bound.
    pub(super) fn take_health_recovery(&mut self, host_still_bound: bool, now: Instant) -> bool {
        if !std::mem::take(&mut self.recovery_owed) {
            return false;
        }
        self.absorb_lagged_disconnect_until =
            host_still_bound.then_some(now + LAGGED_DISCONNECT_WINDOW);
        true
    }

    /// Consumes `recovery_owed` when the notification stream binds a host.
    pub(super) fn take_host_bound_recovery(&mut self) -> bool {
        self.absorb_lagged_disconnect_until = None;
        std::mem::take(&mut self.recovery_owed)
    }

    #[cfg(test)]
    pub(super) fn age(&mut self, by: Duration) {
        self.absorb_lagged_disconnect_until = self
            .absorb_lagged_disconnect_until
            .and_then(|until| until.checked_sub(by));
    }
}

/// A pane that keeps itself current on its own schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum LivePane {
    /// The Candidates list, and the open candidate's page.
    Candidates,
    /// The Work pane's Agents view.
    Agents,
    /// The places agents hold, in Settings.
    AgentPlaces,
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
            LivePane::AgentPlaces => Message::AgentPlaces(super::agent_places::Action::Due),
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
        if !self.live_panes_active() {
            return Task::none();
        }
        if self.candidates_enabled() {
            self.candidates_ui.owe();
        }
        self.agents_ui.owe();
        self.agent_places.owe();
        Task::batch([
            self.candidates_caught_up(),
            self.agents_caught_up(),
            self.agent_places_caught_up(),
        ])
    }

    /// Owes every live pane a read once when `DaemonHealth` turns responsive
    /// after an outage. Arms lagged-disconnect absorption only when this signal
    /// actually performs the recovery while the notification stream is still
    /// bound.
    pub(super) fn live_panes_health_returned(&mut self) -> Task<Message> {
        if self
            .live_panes
            .take_health_recovery(self.notification_ui.has_bound_host(), Instant::now())
        {
            if self.work_board_watched() {
                self.work_ui.reconnect_if_lost();
            }
            let mut tasks = vec![self.live_panes_owed()];
            if crate::device::is_remote() {
                tasks.push(self.device_daemon_returned_pull_requests());
            }
            Task::batch(tasks)
        } else {
            Task::none()
        }
    }

    /// Owes every live pane a read once when the notification stream binds a
    /// host after an outage or disconnect, and replaces the Work board watch if
    /// it was disconnected or bound to an earlier daemon incarnation.
    pub(super) fn live_panes_host_bound(&mut self) -> Task<Message> {
        let recovered = self.live_panes.take_host_bound_recovery();
        if self.work_board_watched() {
            if recovered {
                self.work_ui.reconnect_if_lost();
            }
            self.work_ui
                .reconnect_if_daemon_changed(self.notification_ui.bound_host());
        }
        if recovered {
            let mut tasks = vec![self.live_panes_owed()];
            if crate::device::is_remote() {
                tasks.push(self.device_daemon_returned_pull_requests());
            }
            Task::batch(tasks)
        } else {
            Task::none()
        }
    }

    /// Whether a Work pane is open, even while momentarily unfocused,
    /// occluded, covered by a modal, or scrolled out of view. Used to keep
    /// wake detection's clock baseline alive across brief visibility flips so
    /// a suspend during one is not missed, without keeping the wake timer
    /// alive when no Work pane is open.
    pub(super) fn live_panes_active(&self) -> bool {
        self.durable
            .cards
            .iter()
            .any(|card| card.kind == CardKind::Work && card.existence.is_open())
            || self.agent_places_on_screen()
    }
}

#[cfg(test)]
pub(super) mod tests {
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

    fn proof(id: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: crate::model::HostSessionId::new(id),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new(id),
        }
    }

    /// A window whose focused pane is Work, on `layout`.
    pub(in crate::app) fn open_work_on(layout: crate::work_ui::Layout) -> (Cagents, CardId) {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.settings.candidates_enabled = true;
        app.refresh_ui.focused = true;
        app.refresh_ui.occluded = None;
        app.workspace.resize_viewport(1200.0);
        drop(app.update_work_ui(crate::work_ui::Action::Layout(layout)));
        drop(app.open_utility_card(CardKind::Work));
        let card = app
            .durable
            .cards
            .iter()
            .find(|card| card.kind == CardKind::Work && card.existence.is_open())
            .expect("work card open")
            .id;
        app.workspace.resize_viewport(1200.0);
        app.set_presence(card, Exposure::Visible, Residency::Hot);
        app.agents_ui.reset();
        app.candidates_ui.reset();
        (app, card)
    }

    fn empty_sessions() -> crate::agent_execution::directory::Sessions {
        crate::agent_execution::directory::Sessions {
            scope: crate::agent_execution::directory::Scope::All,
            caller: None,
            sessions: Vec::new(),
        }
    }

    /// Reconnect loops without a disconnect do not break backoff, and a
    /// returning daemon triggers exactly one catch-up read regardless of
    /// whether `DaemonHealth(Responsive)` or `HostBound` arrives first.
    #[test]
    fn rebind_and_health_recovery_trigger_one_catchup_read_and_preserve_backoff() {
        for health_first in [true, false] {
            let (mut app, _card) = open_work_on(crate::work_ui::Layout::Agents);
            // Initial bind on startup does not owe a read.
            drop(app.update_notifications(notification_ui::Action::HostBound(proof("h1"))));
            assert!(!app.agents_ui.reading());
            assert!(!app.agents_ui.owed());
            assert!(!app.candidates_ui.list_owed());

            // Put Agents into failure backoff.
            let ticket = app.agents_ui.begin_fetch().unwrap();
            drop(app.update_agents_ui(crate::agents_ui::Action::Loaded {
                ticket,
                result: Err("database is locked".into()),
            }));
            assert!(!app.agents_ui.reading());

            // A repeated HostBound without an intervening disconnect must not
            // defeat backoff.
            drop(app.update_notifications(notification_ui::Action::HostBound(proof("h1"))));
            assert!(!app.agents_ui.reading());
            assert!(!app.agents_ui.owed());

            // Standalone notification watch drop -> first HostBound owes once.
            drop(app.update_notifications(notification_ui::Action::HostDisconnected));
            drop(app.update_notifications(notification_ui::Action::HostBound(proof("h2"))));
            assert!(app.agents_ui.reading(), "rebind catches Agents up");
            assert!(
                !app.agents_ui.owed(),
                "debt consumed by the started read rather than lingering"
            );
            let ticket = app.agents_ui.reading_ticket().unwrap();
            drop(app.update_agents_ui(crate::agents_ui::Action::Loaded {
                ticket,
                result: Ok(Box::new(crate::agents_ui::Read::of(empty_sessions(), 1))),
            }));

            // Ordinary outage: both DaemonHealth(Unreachable) and HostDisconnected,
            // then DaemonHealth(Responsive) and HostBound in either order.
            drop(app.update(Message::DaemonHealth(
                crate::daemon_health::State::Unreachable {
                    since: std::time::SystemTime::UNIX_EPOCH,
                },
            )));
            drop(app.update_notifications(notification_ui::Action::HostDisconnected));

            if health_first {
                drop(app.update(Message::DaemonHealth(
                    crate::daemon_health::State::Responsive,
                )));
                assert!(app.agents_ui.reading());
                assert!(!app.agents_ui.owed());
                drop(app.update_notifications(notification_ui::Action::HostBound(proof("h3"))));
            } else {
                drop(app.update_notifications(notification_ui::Action::HostBound(proof("h3"))));
                assert!(app.agents_ui.reading());
                assert!(!app.agents_ui.owed());
                drop(app.update(Message::DaemonHealth(
                    crate::daemon_health::State::Responsive,
                )));
            }
            assert!(
                app.agents_ui.reading(),
                "first recovery signal started the catch-up read"
            );
            assert!(
                !app.agents_ui.owed(),
                "second recovery signal must not queue a duplicate follow-up read (health_first={health_first})"
            );
            let ticket = app.agents_ui.reading_ticket().unwrap();
            drop(app.update_agents_ui(crate::agents_ui::Action::Loaded {
                ticket,
                result: Ok(Box::new(crate::agents_ui::Read::of(empty_sessions(), 2))),
            }));

            // A subsequent standalone disconnect/rebind immediately after
            // recovery (including when HostBound preceded Responsive) must
            // still trigger a catch-up read rather than being swallowed.
            drop(app.update_notifications(notification_ui::Action::HostDisconnected));
            drop(app.update_notifications(notification_ui::Action::HostBound(proof("h4"))));
            assert!(
                app.agents_ui.reading(),
                "fresh disconnect/rebind after recovery must still catch Agents up (health_first={health_first})"
            );
            let ticket = app.agents_ui.reading_ticket().unwrap();
            drop(app.update_agents_ui(crate::agents_ui::Action::Loaded {
                ticket,
                result: Ok(Box::new(crate::agents_ui::Read::of(empty_sessions(), 3))),
            }));
        }

        // Lagged HostDisconnected arriving AFTER DaemonHealth(Responsive)
        // must also not queue a duplicate read on the subsequent HostBound.
        let (mut app, _card) = open_work_on(crate::work_ui::Layout::Agents);
        drop(app.update_notifications(notification_ui::Action::HostBound(proof("h1"))));
        let ticket = app.agents_ui.begin_fetch().unwrap();
        drop(app.update_agents_ui(crate::agents_ui::Action::Loaded {
            ticket,
            result: Ok(Box::new(crate::agents_ui::Read::of(empty_sessions(), 10))),
        }));
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Unreachable {
                since: std::time::SystemTime::UNIX_EPOCH,
            },
        )));
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        assert!(app.agents_ui.reading());
        assert!(!app.agents_ui.owed());
        drop(app.update_notifications(notification_ui::Action::HostDisconnected));
        drop(app.update_notifications(notification_ui::Action::HostBound(proof("h2"))));
        assert!(
            !app.agents_ui.owed(),
            "lagged disconnect/rebind for the same outage must not queue a duplicate read"
        );
        let ticket = app.agents_ui.reading_ticket().unwrap();
        drop(app.update_agents_ui(crate::agents_ui::Action::Loaded {
            ticket,
            result: Ok(Box::new(crate::agents_ui::Read::of(empty_sessions(), 4))),
        }));

        // Transient Unresponsive -> Responsive where the watch stream never
        // drops: once the lagged-disconnect window elapses, a later real
        // HostDisconnected -> HostBound still catches live panes up.
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Unresponsive {
                since: std::time::SystemTime::UNIX_EPOCH,
                timeout: Duration::from_secs(5),
            },
        )));
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        assert!(app.agents_ui.reading());
        let ticket = app.agents_ui.reading_ticket().unwrap();
        drop(app.update_agents_ui(crate::agents_ui::Action::Loaded {
            ticket,
            result: Ok(Box::new(crate::agents_ui::Read::of(empty_sessions(), 5))),
        }));
        app.live_panes
            .age(LAGGED_DISCONNECT_WINDOW + Duration::from_secs(1));
        drop(app.update_notifications(notification_ui::Action::HostDisconnected));
        drop(app.update_notifications(notification_ui::Action::HostBound(proof("h3"))));
        assert!(
            app.agents_ui.reading(),
            "later disconnect after absorption window must catch Agents up"
        );
    }

    /// Wake detection stays alive across focus, occlusion, modal, and viewport
    /// flips while Work is open, and stops once Work closes.
    #[test]
    fn wake_subscription_survives_visibility_flips_while_work_is_open() {
        let (mut app, card) = open_work_on(crate::work_ui::Layout::Agents);
        assert!(
            !identities(app.computer_wake_subscription()).is_empty(),
            "wake subscription runs while Work is open"
        );

        app.refresh_ui.focused = false;
        assert!(!identities(app.computer_wake_subscription()).is_empty());

        app.refresh_ui.occluded = Some(true);
        assert!(!identities(app.computer_wake_subscription()).is_empty());

        app.set_presence(card, Exposure::Offscreen, Residency::Hot);
        assert!(!identities(app.computer_wake_subscription()).is_empty());

        drop(app.update_work_ui(crate::work_ui::Action::Layout(
            crate::work_ui::Layout::Board,
        )));
        assert!(!identities(app.computer_wake_subscription()).is_empty());

        // Closing Work resets Agents and stops the wake subscription.
        app.teardown_removed_card(card);
        std::sync::Arc::make_mut(&mut app.durable)
            .cards
            .retain(|c| c.id != card);
        assert!(app.agents_ui.due_at().is_none());
        assert!(identities(app.computer_wake_subscription()).is_empty());

        // Outage recovery while no Work pane is open must not owe reads or
        // leak the wake subscription.
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Unreachable {
                since: std::time::SystemTime::UNIX_EPOCH,
            },
        )));
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        assert!(!app.agents_ui.owed());
        assert!(identities(app.computer_wake_subscription()).is_empty());
    }

    /// Agents visibility gates its timer and reads; returning to view catches
    /// up only when due, ComputerWoke catches up through backoff, and the
    /// deadline timer re-arms when reads start, finish, or abandon.
    #[test]
    fn agents_visibility_catchup_and_deadline_rearming() {
        let (mut app, card) = open_work_on(crate::work_ui::Layout::Agents);
        assert!(app.agents_watched());
        assert!(identities(app.agents_subscription()).is_empty());

        // Starting a read arms the deadline timer to `ABANDON_AFTER`.
        drop(app.agents_shown());
        assert!(app.agents_ui.reading());
        let in_flight_id = identities(app.agents_subscription());
        assert_eq!(in_flight_id.len(), 1);
        // Unrelated checks keep the exact same recipe identity.
        assert_eq!(identities(app.agents_subscription()), in_flight_id);

        // Finishing the read moves the deadline to `CADENCE` (new identity).
        let ticket = app.agents_ui.reading_ticket().unwrap();
        drop(app.update_agents_ui(crate::agents_ui::Action::Loaded {
            ticket,
            result: Ok(Box::new(crate::agents_ui::Read::of(empty_sessions(), 100))),
        }));
        let settled_id = identities(app.agents_subscription());
        assert_eq!(settled_id.len(), 1);
        assert_ne!(settled_id, in_flight_id);

        // Focus loss, occlusion, offscreen, or switching Work layout hides the
        // subscription and prevents reads.
        app.refresh_ui.focused = false;
        assert!(!app.agents_watched());
        assert!(identities(app.agents_subscription()).is_empty());
        app.refresh_ui.focused = true;

        app.refresh_ui.occluded = Some(true);
        assert!(!app.agents_watched());
        app.refresh_ui.occluded = None;

        // Moving Work offscreen (by opening enough panes to exceed the
        // viewport and scrolling to the far end) hides the subscription until
        // Work returns.
        for kind in [
            CardKind::Settings,
            CardKind::Accounts,
            CardKind::Automations,
        ] {
            drop(app.open_utility_card(kind));
        }
        drop(app.reconcile_slots());
        app.workspace.resize_viewport(600.0);
        app.workspace.native_scroll(5000.0, 600.0);
        assert!(!app.agents_watched());
        assert!(identities(app.agents_subscription()).is_empty());
        app.workspace.native_scroll(0.0, 600.0);
        assert!(app.agents_watched());

        drop(app.update_work_ui(crate::work_ui::Action::Layout(
            crate::work_ui::Layout::Board,
        )));
        assert!(!app.agents_watched());
        drop(app.update_work_ui(crate::work_ui::Action::Layout(
            crate::work_ui::Layout::Agents,
        )));
        assert!(app.agents_watched());
        assert!(
            app.agents_ui.reading(),
            "returning to Agents reads immediately"
        );
        let ticket = app.agents_ui.reading_ticket().unwrap();
        drop(app.update_agents_ui(crate::agents_ui::Action::Loaded {
            ticket,
            result: Ok(Box::new(crate::agents_ui::Read::of(empty_sessions(), 101))),
        }));

        // Catch-up does nothing while fresh, and reads once CADENCE elapses.
        drop(app.agents_caught_up());
        assert!(!app.agents_ui.reading());
        app.agents_ui.age(Duration::from_secs(30));
        drop(app.agents_caught_up());
        assert!(app.agents_ui.reading());

        // Failure enters backoff; ComputerWoke overrides backoff immediately.
        let ticket = app.agents_ui.reading_ticket().unwrap();
        drop(app.update_agents_ui(crate::agents_ui::Action::Loaded {
            ticket,
            result: Err("database is locked".into()),
        }));
        let failed_id = identities(app.agents_subscription());
        assert_ne!(failed_id, settled_id);
        drop(app.computer_woke(Duration::from_secs(60)));
        assert!(app.agents_ui.reading(), "ComputerWoke catches Agents up");

        // Closing Work resets Agents state completely.
        app.teardown_removed_card(card);
        assert!(!app.agents_ui.reading());
        assert!(app.agents_ui.due_at().is_none());
    }

    /// Candidates deadline chooses `min(list_due_at, page_due_at)` and re-arms
    /// when a read starts or finishes.
    #[test]
    fn candidates_deadline_tracks_earliest_of_list_and_page() {
        let (mut app, _card) = open_work_on(crate::work_ui::Layout::Candidates);
        drop(app.candidates_shown());
        assert!(app.candidates_ui.reading());
        let list_in_flight = identities(app.candidates_subscription());
        assert_eq!(list_in_flight.len(), 1);

        let ticket = app.candidates_ui.reading_ticket().unwrap();
        drop(
            app.update_candidates_ui(crate::candidates_ui::Action::Listed(
                ticket,
                Ok(Some(crate::candidates_ui::Listed::new(
                    Vec::new(),
                    Vec::new(),
                    None,
                ))),
            )),
        );
        let list_settled = identities(app.candidates_subscription());
        assert_eq!(list_settled.len(), 1);
        assert_ne!(list_settled, list_in_flight);

        // Opening a candidate page starts a Show read (ABANDON_AFTER = 30 s >
        // LIST_POLL = 10 s), so `min(list_due_at, page_due_at)` stays on the
        // earlier list deadline while Show is in flight.
        let candidate_id = crate::candidates::CandidateId::from(uuid::Uuid::from_u128(1));
        drop(app.candidates_ui.open_page(candidate_id));
        assert_eq!(identities(app.candidates_subscription()), list_settled);

        // Once Show settles, the page's PAGE_POLL (5 s) is earlier than
        // LIST_POLL (10 s) and re-arms the shared Candidates subscription.
        let page_ticket = app.candidates_ui.page_reading_ticket().unwrap();
        drop(app.update_candidates_ui(crate::candidates_ui::Action::Page(
            crate::candidates_ui::page::Action::Shown(page_ticket, Ok(None)),
        )));
        let page_id = identities(app.candidates_subscription());
        assert_eq!(page_id.len(), 1);
        assert_ne!(page_id, list_settled);
    }

    /// Daemon-pushed `CandidatesChanged` catches up immediately while watched,
    /// queues a follow-up read when arriving mid-read or while hidden, and is a
    /// no-op when Candidates are disabled or Work is closed.
    #[test]
    fn candidates_changed_push_catches_up_immediately_and_queues_when_hidden_or_in_flight() {
        let (mut app, card) = open_work_on(crate::work_ui::Layout::Candidates);
        // Settle an initial list read so the list is fresh (not due by cadence).
        drop(app.candidates_shown());
        let first_ticket = app.candidates_ui.reading_ticket().unwrap();
        drop(
            app.update_candidates_ui(crate::candidates_ui::Action::Listed(
                first_ticket,
                Ok(Some(crate::candidates_ui::Listed::new(
                    Vec::new(),
                    Vec::new(),
                    None,
                ))),
            )),
        );
        assert!(!app.candidates_ui.reading());
        assert!(!app.candidates_ui.list_owed());

        // 1. Push while watched -> reads immediately even though list is fresh.
        drop(app.update_notifications(notification_ui::Action::CandidatesChanged));
        assert!(app.candidates_ui.reading());
        assert!(!app.candidates_ui.list_owed());

        // 2. Push arriving while a read is already in flight stays owed and
        // starts one follow-up read as soon as the in-flight read succeeds.
        let second_ticket = app.candidates_ui.reading_ticket().unwrap();
        drop(app.update_notifications(notification_ui::Action::CandidatesChanged));
        assert!(app.candidates_ui.list_owed());
        assert_eq!(app.candidates_ui.reading_ticket(), Some(second_ticket));
        drop(
            app.update_candidates_ui(crate::candidates_ui::Action::Listed(
                second_ticket,
                Ok(Some(crate::candidates_ui::Listed::new(
                    Vec::new(),
                    Vec::new(),
                    None,
                ))),
            )),
        );
        assert!(
            app.candidates_ui.reading(),
            "push arriving mid-read must trigger one follow-up read on completion"
        );
        assert!(!app.candidates_ui.list_owed());
        let third_ticket = app.candidates_ui.reading_ticket().unwrap();
        assert_ne!(third_ticket, second_ticket);
        drop(
            app.update_candidates_ui(crate::candidates_ui::Action::Listed(
                third_ticket,
                Ok(Some(crate::candidates_ui::Listed::new(
                    Vec::new(),
                    Vec::new(),
                    None,
                ))),
            )),
        );
        assert!(!app.candidates_ui.reading());

        // 3. Open candidate page receiving CandidatesChanged mid-Show catches
        // up immediately once the wrapped Action::Answer(..., Shown(Ok)) lands.
        let candidate_id = crate::candidates::CandidateId::from(uuid::Uuid::from_u128(9));
        drop(app.candidates_ui.open_page(candidate_id));
        let visit = app.candidates_ui.page_visit().unwrap();
        let first_page_ticket = app.candidates_ui.page_reading_ticket().unwrap();
        drop(app.update_notifications(notification_ui::Action::CandidatesChanged));
        assert!(app.candidates_ui.page_owed());
        // Settle the list read that CandidatesChanged also started.
        let list_ticket = app.candidates_ui.reading_ticket().unwrap();
        drop(app.update_candidates_ui(crate::candidates_ui::Action::Listed(list_ticket, Ok(None))));
        // Completing the in-flight page Show via Action::Answer must kick off
        // the owed follow-up page Show immediately.
        drop(
            app.update_candidates_ui(crate::candidates_ui::Action::Answer(
                visit,
                crate::candidates_ui::page::Action::Shown(first_page_ticket, Ok(None)),
            )),
        );
        let second_page_ticket = app
            .candidates_ui
            .page_reading_ticket()
            .expect("owed page follow-up Show must start on Answer(Shown(Ok))");
        assert_ne!(second_page_ticket, first_page_ticket);
        assert!(!app.candidates_ui.page_owed());
        drop(
            app.update_candidates_ui(crate::candidates_ui::Action::Answer(
                visit,
                crate::candidates_ui::page::Action::Shown(second_page_ticket, Ok(None)),
            )),
        );
        assert!(app.candidates_ui.page_reading_ticket().is_none());

        // 4. Switching Work to Worktrees with an open candidate page: settle
        // the layout-switch list read, then a push refreshes the list only
        // without looping on the hidden page's debt.
        drop(app.update_work_ui(crate::work_ui::Action::Layout(
            crate::work_ui::Layout::Worktrees,
        )));
        if let Some(switch_ticket) = app.candidates_ui.reading_ticket() {
            drop(
                app.update_candidates_ui(crate::candidates_ui::Action::Listed(
                    switch_ticket,
                    Ok(None),
                )),
            );
        }
        assert!(!app.candidates_ui.reading());
        drop(app.update_notifications(notification_ui::Action::CandidatesChanged));
        assert!(app.candidates_ui.reading());
        assert!(!app.candidates_ui.list_owed());
        assert!(app.candidates_ui.page_owed());
        let wt_ticket = app.candidates_ui.reading_ticket().unwrap();
        drop(app.update_candidates_ui(crate::candidates_ui::Action::Listed(wt_ticket, Ok(None))));
        assert!(!app.candidates_ui.reading());
        assert!(app.candidates_ui.page_reading_ticket().is_none());

        // 5. Failure backoff: a live push overrides backoff once without looping.
        drop(app.update_work_ui(crate::work_ui::Action::Layout(
            crate::work_ui::Layout::Candidates,
        )));
        let t = app
            .candidates_ui
            .reading_ticket()
            .expect("switching back to Candidates starts a list read");
        drop(
            app.update_candidates_ui(crate::candidates_ui::Action::Listed(
                t,
                Err("database is locked".into()),
            )),
        );
        assert!(!app.candidates_ui.reading());
        drop(app.update_notifications(notification_ui::Action::CandidatesChanged));
        assert!(
            app.candidates_ui.reading(),
            "live CandidatesChanged push overrides failure backoff"
        );
        assert!(!app.candidates_ui.list_owed());
        let retry_ticket = app.candidates_ui.reading_ticket().unwrap();
        drop(
            app.update_candidates_ui(crate::candidates_ui::Action::Listed(
                retry_ticket,
                Err("still locked".into()),
            )),
        );
        assert!(!app.candidates_ui.reading());
        assert!(!app.candidates_ui.list_owed());

        // 6. Push while hidden (unfocused) does not read immediately, marks
        // owed, and reads immediately once the view returns.
        app.refresh_ui.focused = false;
        drop(app.update_notifications(notification_ui::Action::CandidatesChanged));
        assert!(!app.candidates_ui.reading());
        assert!(app.candidates_ui.list_owed());
        app.refresh_ui.focused = true;
        drop(app.candidates_caught_up());
        assert!(app.candidates_ui.reading());
        let fourth_ticket = app.candidates_ui.reading_ticket().unwrap();
        drop(
            app.update_candidates_ui(crate::candidates_ui::Action::Listed(
                fourth_ticket,
                Ok(Some(crate::candidates_ui::Listed::new(
                    Vec::new(),
                    Vec::new(),
                    None,
                ))),
            )),
        );

        // 7. Disabled Candidates or closed Work ignores CandidatesChanged.
        app.settings.candidates_enabled = false;
        drop(app.update_notifications(notification_ui::Action::CandidatesChanged));
        assert!(!app.candidates_ui.reading());
        assert!(!app.candidates_ui.list_owed());

        app.settings.candidates_enabled = true;
        app.teardown_removed_card(card);
        std::sync::Arc::make_mut(&mut app.durable)
            .cards
            .retain(|c| c.id != card);
        drop(app.update_notifications(notification_ui::Action::CandidatesChanged));
        assert!(!app.candidates_ui.reading());
        assert!(!app.candidates_ui.list_owed());
    }
}
