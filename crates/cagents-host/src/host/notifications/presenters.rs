//! Which other computer shows this daemon's notices on its desktop; see
//! [`crate::terminal_ipc::named::PresentNotices`].
//!
//! A person who works on this computer from another one is looking at that
//! one, so a notice goes to its desktop rather than to both. Whoever last
//! used a window decides: this computer's own desktop keeps its notices while
//! its own windows are the ones in use.
//!
//! An offer lasts as long as its connection, and the window's next connection
//! takes it over. A notice counts as shown there once that computer says so,
//! and one it declines or doesn't confirm comes back here, so the worst a lost
//! connection does is show it on this desktop.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use uuid::Uuid;

use super::super::state::ClientId;
use crate::{
    notifications::{Event, Kind, Notice, Preferences, Presence, Side, Snapshot, Target},
    terminal_ipc::named::{CarriedNotice, MAX_CARRIED_NOTICES},
};

/// How long the other computer has to confirm a notice: as long as its
/// daemon waits for its desktop, and the way there and back.
pub(super) const CONFIRMATION: Duration =
    crate::notifications::TEST_TIMEOUT.saturating_add(Duration::from_secs(5));

/// Requests about one use of a window can differ by this much, since each says
/// how long ago it was and takes its own time to arrive.
const SAME_USE: Duration = Duration::from_secs(1);

/// How long after this daemon starts a window that turns up may be one from
/// before it, whose keyboard says nothing about when it was last used.
pub(super) const RETURN: Duration = Duration::from_secs(60);

/// How long after a computer drops off the network its person still counts as
/// working from it. It may only sleep, and what comes meanwhile is for them
/// to find when it returns.
const DROPPED: Duration = Duration::from_secs(30 * 60);

/// What a window on another computer says of its desktop.
pub(in crate::host) struct Offered {
    pub window: Uuid,
    /// How long ago the window last gained or lost the keyboard.
    pub idle: Duration,
    /// `None` withdraws the offer.
    pub preferences: Option<Preferences>,
    pub posted: Vec<Uuid>,
    pub declined: Vec<Uuid>,
}

struct Offer {
    window: Uuid,
    preferences: Preferences,
    /// When the window last gained or lost the keyboard. One left in front of
    /// an empty desk keeps it, so having it says nothing about now.
    used: Instant,
}

/// A notice handed to another computer's desktop.
struct Shown {
    notice: Notice,
    client: ClientId,
    /// When it was handed over, until that computer says it shows it.
    unconfirmed: Option<Instant>,
}

/// The computer elected to show notices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Presenter {
    pub client: ClientId,
    pub preferences: Preferences,
}

/// Which notices another computer's desktop shows, as of the broker's last
/// pass.
#[derive(Default)]
pub(super) struct Handover {
    pub to: Option<Presenter>,
    /// See [`Presenters::kept`].
    pub kept: BTreeSet<Uuid>,
    /// See [`Presenters::attended`].
    pub attended: Option<Side>,
}

impl Handover {
    /// Whether someone has what `event` is about in front of them. A window
    /// left in front where nobody sits doesn't count.
    pub(super) fn read(&self, windows: &BTreeMap<ClientId, Presence>, event: &Event) -> bool {
        windows
            .values()
            .filter(|window| {
                self.attended
                    .is_none_or(|side| side == Side::of_window(&window.window))
            })
            .any(|window| {
                event
                    .source_session()
                    .is_some_and(|session| window.focused == Some(session))
                    || window.focused_target.as_ref() == Some(&event.target)
            })
    }

    /// The computer `notice` goes to, if not this one. Each computer's own
    /// settings say which kinds it wants, so one the other leaves out stays
    /// here, by this one's.
    pub(super) fn presenter(&self, notice: &Notice) -> Option<Presenter> {
        self.wants(notice.event.evidence.kind)
            .filter(|_| !self.kept.contains(&notice.id))
    }

    fn wants(&self, kind: Kind) -> Option<Presenter> {
        self.to
            .filter(|presenter| presenter.preferences.allows(kind, false))
    }

    /// Whether a desktop shows `notice`, by the settings of whichever it goes
    /// to. `own` are this computer's.
    pub(super) fn allows(&self, own: &Preferences, notice: &Notice, focused: bool) -> bool {
        self.presenter(notice)
            .map_or(*own, |presenter| presenter.preferences)
            .allows(notice.event.evidence.kind, focused)
    }

    /// [`Self::allows`] for a notice about to be recorded.
    pub(super) fn allows_new(&self, own: &Preferences, kind: Kind, focused: bool) -> bool {
        self.wants(kind)
            .map_or(*own, |presenter| presenter.preferences)
            .allows(kind, focused)
    }
}

#[derive(Default)]
pub(super) struct Presenters {
    offers: BTreeMap<ClientId, Offer>,
    /// This computer's own windows, by connection, and when each last gained,
    /// moved or lost the keyboard, if it has.
    here: BTreeMap<ClientId, (Focus, Option<Instant>)>,
    shown: BTreeMap<Uuid, Shown>,
    /// When the last computer to drop off was last used, and when it dropped.
    dropped: Option<(Instant, Instant)>,
    /// Notices another computer gave back, until the next [`Self::settle`].
    back: Vec<Uuid>,
    /// Notices this desktop shows, or another computer couldn't, which stay
    /// here whichever is in use.
    kept: BTreeSet<Uuid>,
}

type Focus = (Option<crate::model::TerminalId>, Option<Target>);

/// What changed when notices were settled.
#[derive(Default)]
pub(super) struct Settled {
    /// Notices for this computer's own desktop after all.
    pub reclaimed: Vec<Notice>,
    /// Whether another computer has something to withdraw or to read again.
    pub changed: bool,
}

impl Presenters {
    /// `client` offers its computer's desktop, or withdraws the offer, and
    /// says which notices it holds. Returns what belongs there now, and
    /// whether the broker has something to do about it.
    pub(super) fn offer(
        &mut self,
        client: ClientId,
        offered: Offered,
        snapshot: &Snapshot,
        now: Instant,
    ) -> (Vec<Notice>, bool) {
        self.succeed(client, offered.window);
        let posted = &offered.posted[..offered.posted.len().min(MAX_CARRIED_NOTICES)];
        let mut changed = false;
        for id in offered.declined.iter().take(MAX_CARRIED_NOTICES) {
            // One that nobody holds was confirmed there, and forgotten here
            // when its connection closed.
            let held = match self.shown.get(id) {
                Some(shown) => shown.client == client,
                None => !self.kept.contains(id) && unread(snapshot, *id).is_some(),
            };
            if held {
                self.shown.remove(id);
                // Once its window offers again, it may show the ones it only
                // took down with its offer.
                if offered.preferences.is_some() {
                    self.kept.insert(*id);
                }
                self.back.push(*id);
                changed = true;
            }
        }
        let Some(preferences) = offered.preferences else {
            for (id, shown) in &mut self.shown {
                if shown.client == client {
                    // `settle` takes back what nobody confirmed.
                    shown.unconfirmed = (!posted.contains(id)).then_some(now);
                }
            }
            return (Vec::new(), self.offers.remove(&client).is_some() || changed);
        };
        self.dropped = None;
        let used = now.checked_sub(offered.idle).unwrap_or(now);
        let old = self.offers.get(&client);
        let used = old
            .map(|old| old.used)
            .filter(|old| used.max(*old) - used.min(*old) < SAME_USE)
            .unwrap_or(used);
        changed |= old.is_none_or(|old| old.preferences != preferences || old.used != used);
        self.offers.insert(
            client,
            Offer {
                window: offered.window,
                preferences,
                used,
            },
        );
        let mut adopted = BTreeSet::new();
        for id in posted {
            if let Some(shown) = self.shown.get_mut(id) {
                if shown.client == client && shown.unconfirmed.take().is_some() {
                    changed = true;
                }
            } else if let Some(notice) = unread(snapshot, *id).filter(|notice| {
                !self.kept.contains(id) && preferences.allows(notice.event.evidence.kind, false)
            }) {
                // Its desktop kept this through a new connection, or a new
                // daemon here.
                adopted.insert(*id);
                self.shown.insert(
                    *id,
                    Shown {
                        notice: notice.clone(),
                        client,
                        unconfirmed: None,
                    },
                );
            }
        }
        // One dropped for newer ones is still up there until this reply, so
        // naming it is no news.
        let dropped = self.keep_newest(|id| {
            snapshot
                .notices
                .iter()
                .position(|notice| notice.id == id)
                .unwrap_or_default()
        });
        changed |= adopted != dropped;
        let notices = self
            .shown
            .values()
            .filter(|shown| shown.client == client)
            .map(|shown| shown.notice.clone())
            .collect();
        (notices, changed)
    }

    /// Drops each desktop's oldest notices past what one may hold. `rank`
    /// counts from the newest.
    fn keep_newest(&mut self, rank: impl Fn(Uuid) -> usize) -> BTreeSet<Uuid> {
        let mut held: BTreeMap<ClientId, Vec<(usize, Uuid)>> = BTreeMap::new();
        for (id, shown) in &self.shown {
            held.entry(shown.client).or_default().push((rank(*id), *id));
        }
        let mut dropped = BTreeSet::new();
        for mut notices in held.into_values() {
            notices.sort_unstable();
            dropped.extend(
                notices
                    .into_iter()
                    .skip(MAX_CARRIED_NOTICES)
                    .map(|(_, id)| id),
            );
        }
        self.shown.retain(|id, _| !dropped.contains(id));
        dropped
    }

    /// Hands `client` what an earlier connection of its window holds. This
    /// end can keep a connection for minutes after the network lost it.
    fn succeed(&mut self, client: ClientId, window: Uuid) {
        let Some(earlier) = self
            .offers
            .iter()
            .find(|(other, offer)| **other != client && offer.window == window)
            .map(|(other, _)| *other)
        else {
            return;
        };
        if let Some(offer) = self.offers.remove(&earlier) {
            self.offers.insert(client, offer);
        }
        for shown in self.shown.values_mut() {
            if shown.client == earlier {
                shown.client = client;
            }
        }
    }

    /// `client`'s connection closed. Whether it had an offer it didn't
    /// withdraw first.
    pub(super) fn forget(&mut self, client: ClientId, now: Instant) -> bool {
        let Some(offer) = self.offers.remove(&client) else {
            return false;
        };
        self.dropped = Some((offer.used, now));
        true
    }

    /// Follows the use of this computer's own windows. While windows are
    /// `returning` to a new daemon, one that turns up with the keyboard may
    /// have had it for hours, so its next change is its first known use.
    pub(super) fn attend(
        &mut self,
        presence: &BTreeMap<ClientId, Presence>,
        now: Instant,
        returning: bool,
    ) {
        self.here.retain(|client, _| presence.contains_key(client));
        for (client, presence) in presence {
            // Those say when they were used themselves; see `offer`.
            if Side::of_window(&presence.window) == Side::Away {
                self.here.remove(client);
                continue;
            }
            let focus = (presence.focused, presence.focused_target.clone());
            let used = match self.here.get(client) {
                Some((old, used)) if *old == focus => *used,
                None if returning || focus == (None, None) => None,
                _ => Some(now),
            };
            self.here.insert(*client, (focus, used));
        }
    }

    /// Someone pressed something in `window` here at `at`, which may have had
    /// the keyboard all along. `presence` says which connection it is known by.
    /// Whether that changes whose windows are in use.
    pub(super) fn use_here(
        &mut self,
        presence: &BTreeMap<ClientId, Presence>,
        window: &str,
        at: Instant,
        now: Instant,
    ) -> bool {
        let before = self.attended(now);
        for (client, _) in presence
            .iter()
            .filter(|(_, presence)| presence.window == window)
        {
            if let Some((_, used)) = self.here.get_mut(client) {
                *used = (*used).max(Some(at));
            }
        }
        self.attended(now) != before
    }

    /// The computer notices go to now, if not this one.
    pub(super) fn elected(&self) -> Option<Presenter> {
        let here = self.used_here();
        self.offers
            .iter()
            .max_by_key(|(_, offer)| offer.used)
            .filter(|(_, offer)| Some(offer.used) >= here)
            .map(|(client, offer)| Presenter {
                client: *client,
                preferences: offer.preferences,
            })
    }

    fn used_here(&self) -> Option<Instant> {
        self.here.values().filter_map(|(_, used)| *used).max()
    }

    /// Whose windows are in use, once another computer offers its desktop.
    /// Without an offer nothing says which are, except for a while after one
    /// is lost.
    pub(super) fn attended(&self, now: Instant) -> Option<Side> {
        if self.offers.is_empty() {
            let (used, since) = self.dropped?;
            return (now < since + DROPPED).then(|| {
                if Some(used) >= self.used_here() {
                    Side::Away
                } else {
                    Side::Here
                }
            });
        }
        Some(match self.elected() {
            Some(_) => Side::Away,
            None => Side::Here,
        })
    }

    /// This desktop shows `notice`, so no other is to show it again.
    pub(super) fn keep(&mut self, notice: Uuid) {
        self.kept.insert(notice);
    }

    /// Whether another computer holds `notice`.
    pub(super) fn holds(&self, notice: Uuid) -> bool {
        self.shown.contains_key(&notice)
    }

    /// The notices that stay on this desktop whichever computer is in use.
    pub(super) fn kept(&self) -> &BTreeSet<Uuid> {
        &self.kept
    }

    /// Hands `notice` to `client`'s desktop. The oldest gives way once it
    /// holds as many as one may. One that can't be carried there stays here
    /// instead, which `false` says.
    pub(super) fn show(&mut self, client: ClientId, notice: Notice, now: Instant) -> bool {
        if CarriedNotice::new(&notice).is_none() {
            self.kept.insert(notice.id);
            return false;
        }
        self.shown.insert(
            notice.id,
            Shown {
                notice,
                client,
                unconfirmed: Some(now),
            },
        );
        true
    }

    /// Drops what no longer belongs on another desktop: notices read or
    /// replaced, ones neither computer wants, and any left with a computer
    /// that went away. One it gave back or never confirmed comes back.
    /// `allows` is what this computer wants.
    pub(super) fn settle(
        &mut self,
        snapshot: &Snapshot,
        allows: impl Fn(Kind) -> bool,
        now: Instant,
    ) -> Settled {
        // Newest first, as the journal lists them.
        let current: BTreeMap<Uuid, (usize, &Notice)> = snapshot
            .notices
            .iter()
            .filter(|notice| !notice.acknowledged)
            .enumerate()
            .map(|(rank, notice)| (notice.id, (rank, notice)))
            .collect();
        let mut settled = Settled::default();
        self.dropped = self.dropped.filter(|(_, since)| now < *since + DROPPED);
        for shown in self.shown.values() {
            if shown
                .unconfirmed
                .is_some_and(|since| now >= since + CONFIRMATION)
            {
                // Until it asks again, nothing more waits on it. A computer
                // without a desktop has nowhere else to show this one, so it
                // can still go there then.
                if let Some(offer) = self.offers.remove(&shown.client) {
                    self.dropped = Some((offer.used, now));
                }
            }
        }
        for id in self.back.drain(..) {
            settled.changed = true;
            if let Some((_, notice)) = current.get(&id) {
                settled.reclaimed.push((*notice).clone());
            }
        }
        self.kept.retain(|id| current.contains_key(id));
        let offers = &self.offers;
        self.shown.retain(|id, shown| {
            let Some((_, notice)) = current.get(id) else {
                settled.changed = true;
                return false;
            };
            let kind = notice.event.evidence.kind;
            let offer = offers.get(&shown.client);
            // One only this computer wants stays until the other declines it.
            if !allows(kind) && !offer.is_some_and(|offer| offer.preferences.allows(kind, false)) {
                settled.changed = true;
                return false;
            }
            if offer.is_none() {
                settled.changed = true;
                if shown.unconfirmed.is_some() {
                    settled.reclaimed.push((*notice).clone());
                }
                return false;
            }
            // Previews turned off here since are gone from the copy too.
            shown.notice = (*notice).clone();
            true
        });
        settled.changed |= !self.keep_newest(|id| current[&id].0).is_empty();
        settled
    }

    /// When the first notice still unconfirmed comes back, or a computer that
    /// dropped off stops counting.
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.shown
            .values()
            .filter_map(|shown| shown.unconfirmed)
            .map(|since| since + CONFIRMATION)
            .chain(self.dropped.map(|(_, since)| since + DROPPED))
            .min()
    }
}

fn unread(snapshot: &Snapshot, id: Uuid) -> Option<&Notice> {
    snapshot
        .notices
        .iter()
        .find(|notice| notice.id == id && !notice.acknowledged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::TerminalId,
        notifications::{Event, Evidence},
    };

    const LAPTOP: ClientId = 1;
    const TABLET: ClientId = 2;
    const OWN: ClientId = 3;

    fn notice(kind: Kind) -> Notice {
        Notice {
            id: Uuid::new_v4(),
            event: Event {
                target: Target::Session(TerminalId::new()),
                source_session: None,
                provider: None,
                directory: None,
                destination: None,
                evidence: Evidence {
                    key: "turn".into(),
                    kind,
                },
                content: None,
            },
            delivered: false,
            acknowledged: false,
            window: None,
        }
    }

    fn listed(notices: &[Notice]) -> Snapshot {
        Snapshot {
            notices: notices.to_vec(),
            ..Default::default()
        }
    }

    fn presence(window: &str, focused: bool) -> Presence {
        Presence {
            window: window.into(),
            focused: focused.then(TerminalId::new),
            ..Default::default()
        }
    }

    /// What `client`'s window offers when it gained or lost the keyboard now.
    fn offered(client: ClientId, posted: &[Uuid]) -> Offered {
        Offered {
            window: Uuid::from_u128(client.into()),
            idle: Duration::ZERO,
            preferences: Some(Preferences::default()),
            posted: posted.to_vec(),
            declined: Vec::new(),
        }
    }

    fn offer(presenters: &mut Presenters, client: ClientId, now: Instant) {
        presenters.offer(client, offered(client, &[]), &Snapshot::default(), now);
    }

    fn elected(presenters: &Presenters) -> Option<ClientId> {
        presenters.elected().map(|presenter| presenter.client)
    }

    /// A chat left in front at home isn't being read by whoever works from
    /// the laptop, and the other way round.
    #[test]
    fn only_a_window_in_use_counts_as_reading() {
        let start = Instant::now();
        let mut presenters = Presenters::default();
        let mut handover = Handover::default();
        let at_home = presence("main", true);
        let mut event = notice(Kind::Succeeded).event;
        event.target = Target::Session(at_home.focused.unwrap());
        event.source_session = at_home.focused;
        let mut windows = BTreeMap::from([(OWN, at_home.clone())]);
        presenters.attend(&windows, start, false);
        handover.attended = presenters.attended(start);
        assert!(handover.read(&windows, &event), "nobody else offered");

        offer(&mut presenters, LAPTOP, start + Duration::from_secs(10));
        handover.attended = presenters.attended(start);
        assert!(!handover.read(&windows, &event));
        let on_laptop = Presence {
            window: "device-home-primary".into(),
            ..at_home
        };
        windows.insert(LAPTOP, on_laptop);
        assert!(handover.read(&windows, &event));

        // They come home, and the laptop is what was left in front.
        windows.insert(OWN, presence("main", true));
        presenters.attend(&windows, start + Duration::from_secs(20), false);
        handover.attended = presenters.attended(start);
        assert!(!handover.read(&windows, &event));
    }

    #[test]
    fn a_laptop_that_drops_off_is_still_where_its_person_works() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut presenters = Presenters::default();
        let mut windows = BTreeMap::from([(OWN, presence("main", true))]);
        presenters.attend(&windows, start, false);
        offer(&mut presenters, LAPTOP, at(10));
        assert!(presenters.forget(LAPTOP, at(20)));
        assert_eq!(presenters.attended(at(21)), Some(Side::Away));
        assert_eq!(elected(&presenters), None, "it can't show anything");
        assert_eq!(presenters.attended(at(20) + DROPPED), None);
        assert_eq!(presenters.deadline(), Some(at(20) + DROPPED));

        // They use a window at home before it returns.
        windows.insert(OWN, presence("main", true));
        presenters.attend(&windows, at(30), false);
        assert_eq!(presenters.attended(at(31)), Some(Side::Here));

        // One that says it is done is no longer where they work.
        offer(&mut presenters, LAPTOP, at(40));
        let done = Offered {
            preferences: None,
            ..offered(LAPTOP, &[])
        };
        presenters.offer(LAPTOP, done, &Snapshot::default(), at(50));
        assert_eq!(presenters.attended(at(51)), None);
    }

    /// Going back to a window that kept the keyboard changes no focus.
    #[test]
    fn typing_in_a_window_left_in_front_brings_its_person_back() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut presenters = Presenters::default();
        let windows = BTreeMap::from([(OWN, presence("main", true))]);
        presenters.attend(&windows, start, false);
        offer(&mut presenters, LAPTOP, at(10));
        assert_eq!(presenters.attended(at(11)), Some(Side::Away));

        assert!(!presenters.use_here(&windows, "other", at(20), at(20)));
        // A press from before the laptop was used says nothing new.
        assert!(!presenters.use_here(&windows, "main", at(5), at(12)));
        assert!(presenters.use_here(&windows, "main", at(20), at(20)));
        assert_eq!(presenters.attended(at(20)), Some(Side::Here));
        assert_eq!(elected(&presenters), None);
        presenters.attend(&windows, at(21), false);
        assert_eq!(presenters.attended(at(21)), Some(Side::Here));
    }

    #[test]
    fn a_window_that_returns_to_a_new_daemon_was_not_just_used() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut presenters = Presenters::default();
        offer(&mut presenters, LAPTOP, start);
        let mut windows = BTreeMap::from([(OWN, presence("main", true))]);
        presenters.attend(&windows, at(5), true);
        presenters.attend(&windows, at(90), false);
        assert_eq!(elected(&presenters), Some(LAPTOP));
        windows.insert(OWN, presence("main", true));
        presenters.attend(&windows, at(100), false);
        assert_eq!(elected(&presenters), None, "they moved to another chat");
    }

    #[test]
    fn notices_go_to_the_computer_last_used() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut presenters = Presenters::default();
        let mut windows = BTreeMap::new();
        assert_eq!(elected(&presenters), None, "nobody offered");
        offer(&mut presenters, LAPTOP, at(0));
        windows.insert(OWN, presence("main", false));
        presenters.attend(&windows, at(1), false);
        assert_eq!(elected(&presenters), Some(LAPTOP), "nobody used one here");

        // Someone sits down here, leaves the window in front, and goes on at
        // the laptop, whose window then loses the keyboard to a browser.
        windows.insert(OWN, presence("main", true));
        presenters.attend(&windows, at(10), false);
        assert_eq!(elected(&presenters), None);
        offer(&mut presenters, LAPTOP, at(20));
        assert_eq!(elected(&presenters), Some(LAPTOP));
        offer(&mut presenters, LAPTOP, at(30));
        // A republished presence is no use of the window.
        presenters.attend(&windows, at(40), false);
        assert_eq!(elected(&presenters), Some(LAPTOP));
        windows.insert(OWN, presence("main", false));
        presenters.attend(&windows, at(50), false);
        assert_eq!(elected(&presenters), None, "they were back here");

        // A laptop that only reconnects was not used just then.
        let idle = Offered {
            idle: Duration::from_secs(30),
            ..offered(LAPTOP, &[])
        };
        presenters.offer(LAPTOP, idle, &Snapshot::default(), at(60));
        assert_eq!(elected(&presenters), None);

        offer(&mut presenters, LAPTOP, at(70));
        offer(&mut presenters, TABLET, at(80));
        assert_eq!(elected(&presenters), Some(TABLET), "one computer at a time");
        assert!(presenters.forget(TABLET, Instant::now()));
        assert_eq!(elected(&presenters), Some(LAPTOP));
        let withdrawn = Offered {
            preferences: None,
            ..offered(LAPTOP, &[])
        };
        presenters.offer(LAPTOP, withdrawn, &Snapshot::default(), at(90));
        assert_eq!(elected(&presenters), None, "its offer was withdrawn");
    }

    #[test]
    fn repeating_an_offer_gives_the_broker_nothing_to_do() {
        let start = Instant::now();
        let mut presenters = Presenters::default();
        offer(&mut presenters, LAPTOP, start);
        // The same moment of use, told again over a slower network.
        let again = Offered {
            idle: Duration::from_millis(4_800),
            ..offered(LAPTOP, &[])
        };
        let (_, changed) = presenters.offer(
            LAPTOP,
            again,
            &Snapshot::default(),
            start + Duration::from_secs(5),
        );
        assert!(!changed);
    }

    #[test]
    fn a_window_working_with_this_computer_from_another_is_not_one_of_its_own() {
        let now = Instant::now();
        let mut presenters = Presenters::default();
        offer(&mut presenters, LAPTOP, now);
        presenters.attend(
            &BTreeMap::from([(OWN, presence("device-0123456789abcdef", true))]),
            now + Duration::from_secs(1),
            false,
        );
        assert_eq!(elected(&presenters), Some(LAPTOP));
    }

    #[test]
    fn a_notice_nobody_confirmed_comes_back_and_a_shown_one_does_not() {
        let now = Instant::now();
        let mut presenters = Presenters::default();
        offer(&mut presenters, LAPTOP, now);
        let (seen, lost) = (notice(Kind::Waiting), notice(Kind::Failed));
        let snapshot = listed(&[seen.clone(), lost.clone()]);
        presenters.show(LAPTOP, seen.clone(), now);
        presenters.show(LAPTOP, lost.clone(), now);
        let (belong, changed) =
            presenters.offer(LAPTOP, offered(LAPTOP, &[seen.id]), &snapshot, now);
        assert_eq!(belong.len(), 2);
        assert!(changed, "the broker waits for one fewer");
        assert_eq!(presenters.deadline(), Some(now + CONFIRMATION));
        let early = presenters.settle(&snapshot, |_| true, now);
        assert!(early.reclaimed.is_empty() && !early.changed);

        // The window hangs.
        let late = presenters.settle(&snapshot, |_| true, now + CONFIRMATION);
        assert_eq!(late.reclaimed, std::slice::from_ref(&lost));
        assert_eq!(presenters.elected(), None);
        // Nothing waits for it any more but the end of its grace.
        assert_eq!(presenters.deadline(), Some(now + CONFIRMATION + DROPPED));

        // This desktop can't show it either, and then the window answers.
        offer(&mut presenters, LAPTOP, now);
        assert!(presenters.show(LAPTOP, lost.clone(), now));

        // The connection closes instead, and this desktop shows it.
        offer(&mut presenters, LAPTOP, now);
        presenters.show(LAPTOP, lost.clone(), now);
        presenters.forget(LAPTOP, Instant::now());
        assert_eq!(
            presenters.settle(&snapshot, |_| true, now).reclaimed,
            std::slice::from_ref(&lost)
        );
        presenters.keep(lost.id);
        let (belong, _) = presenters.offer(LAPTOP, offered(LAPTOP, &[lost.id]), &snapshot, now);
        assert!(belong.is_empty(), "it is up here now");
    }

    #[test]
    fn what_the_other_computer_declines_or_gives_back_comes_here() {
        let now = Instant::now();
        let mut presenters = Presenters::default();
        offer(&mut presenters, LAPTOP, now);
        let notices = [
            notice(Kind::Waiting),
            notice(Kind::Failed),
            notice(Kind::Failed),
        ];
        let [declined, left, back] = &notices;
        let snapshot = listed(&notices);
        for notice in &notices {
            assert!(presenters.show(LAPTOP, notice.clone(), now));
        }
        let answer = Offered {
            declined: vec![declined.id],
            ..offered(LAPTOP, &[left.id, back.id])
        };
        let (belong, changed) = presenters.offer(LAPTOP, answer, &snapshot, now);
        assert!(changed && !belong.contains(declined));
        let settled = presenters.settle(&snapshot, |_| true, now);
        assert_eq!(settled.reclaimed, std::slice::from_ref(declined));
        assert!(presenters.kept().contains(&declined.id));

        // Its daemon went away with one still up; the other left its desktop.
        let withdrawn = Offered {
            preferences: None,
            ..offered(LAPTOP, &[left.id])
        };
        presenters.offer(LAPTOP, withdrawn, &snapshot, now);
        let settled = presenters.settle(&snapshot, |_| true, now);
        assert_eq!(settled.reclaimed, std::slice::from_ref(back));
        assert!(!presenters.kept().contains(&back.id));
        let read = presenters.settle(&Snapshot::default(), |_| true, now);
        assert!(!read.changed && presenters.kept().is_empty());
    }

    #[test]
    fn a_window_that_reconnects_keeps_what_its_lost_connection_held() {
        const AGAIN: ClientId = 9;
        let now = Instant::now();
        let mut presenters = Presenters::default();
        offer(&mut presenters, LAPTOP, now);
        let (seen, new) = (notice(Kind::Waiting), notice(Kind::Failed));
        let snapshot = listed(&[seen.clone(), new.clone()]);
        presenters.show(LAPTOP, seen.clone(), now);
        presenters.offer(LAPTOP, offered(LAPTOP, &[seen.id]), &snapshot, now);
        presenters.show(LAPTOP, new.clone(), now);

        // This end hasn't noticed that the first connection is gone.
        let (belong, _) = presenters.offer(AGAIN, offered(LAPTOP, &[seen.id]), &snapshot, now);
        assert_eq!(belong.len(), 2);
        assert_eq!(elected(&presenters), Some(AGAIN));
        assert!(
            !presenters.forget(LAPTOP, Instant::now()),
            "nothing is left with it"
        );
        let settled = presenters.settle(&snapshot, |_| true, now);
        assert!(settled.reclaimed.is_empty() && !settled.changed);
    }

    #[test]
    fn a_notice_leaves_the_other_desktop_once_read_replaced_or_turned_off() {
        let now = Instant::now();
        let mut presenters = Presenters::default();
        offer(&mut presenters, LAPTOP, now);
        let notices = [
            notice(Kind::Waiting),
            notice(Kind::Succeeded),
            notice(Kind::Failed),
        ];
        for notice in &notices {
            presenters.show(LAPTOP, notice.clone(), now);
        }
        let mut snapshot = listed(&notices);
        snapshot.notices[0].acknowledged = true;
        let own = |kind| kind != Kind::Succeeded;
        let settled = presenters.settle(&snapshot, own, now);
        assert!(settled.changed && settled.reclaimed.is_empty());
        let quiet = || Offered {
            preferences: Some(Preferences {
                success: false,
                ..Default::default()
            }),
            ..offered(LAPTOP, &[])
        };
        let (belong, _) = presenters.offer(LAPTOP, quiet(), &snapshot, now);
        assert_eq!(belong.len(), 2, "the other computer still wanted it");
        let settled = presenters.settle(&snapshot, own, now);
        assert!(settled.changed && settled.reclaimed.is_empty());
        let (belong, _) = presenters.offer(LAPTOP, quiet(), &snapshot, now);
        assert_eq!(belong, [notices[2].clone()]);
    }

    #[test]
    fn a_notice_given_back_after_its_connection_was_forgotten_still_comes_here() {
        let now = Instant::now();
        let mut presenters = Presenters::default();
        offer(&mut presenters, LAPTOP, now);
        let seen = notice(Kind::Waiting);
        let snapshot = listed(std::slice::from_ref(&seen));
        presenters.show(LAPTOP, seen.clone(), now);
        presenters.offer(LAPTOP, offered(LAPTOP, &[seen.id]), &snapshot, now);
        presenters.forget(LAPTOP, Instant::now());
        let gone = presenters.settle(&snapshot, |_| true, now);
        assert!(gone.reclaimed.is_empty(), "it is still up there");

        // Notifications were turned off there before it could reconnect.
        let withdrawn = Offered {
            preferences: None,
            declined: vec![seen.id, Uuid::new_v4()],
            ..offered(LAPTOP, &[])
        };
        assert!(presenters.offer(LAPTOP, withdrawn, &snapshot, now).1);
        let settled = presenters.settle(&snapshot, |_| true, now);
        assert_eq!(settled.reclaimed, [seen]);
    }

    #[test]
    fn a_kind_only_this_computer_wants_is_not_handed_over() {
        let mut handover = Handover {
            to: Some(Presenter {
                client: LAPTOP,
                preferences: Preferences {
                    success: false,
                    while_focused: true,
                    ..Default::default()
                },
            }),
            ..Default::default()
        };
        let own = Preferences {
            failure: false,
            ..Default::default()
        };
        let [asks, done, failed] = [Kind::Waiting, Kind::Succeeded, Kind::Failed].map(notice);
        assert!(handover.presenter(&asks).is_some() && handover.presenter(&failed).is_some());
        assert!(
            handover.allows(&own, &asks, true),
            "by the other's settings"
        );
        assert!(handover.presenter(&done).is_none());
        assert!(handover.allows(&own, &done, false));
        assert!(
            !handover.allows(&own, &done, true),
            "by this one's settings"
        );
        assert!(handover.allows_new(&own, Kind::Failed, false));

        handover.kept.insert(failed.id);
        assert!(handover.presenter(&failed).is_none());
        assert!(!handover.allows(&own, &failed, false));
    }

    #[test]
    fn a_new_connection_takes_its_desktops_notices_with_it() {
        let now = Instant::now();
        let mut presenters = Presenters::default();
        let kept = notice(Kind::Waiting);
        let snapshot = listed(std::slice::from_ref(&kept));
        let (belong, _) = presenters.offer(
            LAPTOP,
            offered(LAPTOP, &[kept.id, Uuid::new_v4()]),
            &snapshot,
            now,
        );
        assert_eq!(belong, [kept], "one this daemon doesn't know is dropped");
        assert_eq!(presenters.deadline(), None);
    }

    #[test]
    fn one_desktop_holds_only_the_newest_notices() {
        let now = Instant::now();
        let mut presenters = Presenters::default();
        offer(&mut presenters, LAPTOP, now);
        let notices: Vec<_> = (0..MAX_CARRIED_NOTICES + 3)
            .map(|_| notice(Kind::Succeeded))
            .collect();
        for notice in &notices {
            presenters.show(LAPTOP, notice.clone(), now);
        }
        let snapshot = listed(&notices);
        assert!(presenters.settle(&snapshot, |_| true, now).changed);
        let (belong, _) = presenters.offer(LAPTOP, offered(LAPTOP, &[]), &snapshot, now);
        assert_eq!(belong.len(), MAX_CARRIED_NOTICES);
        assert!(
            notices[..MAX_CARRIED_NOTICES]
                .iter()
                .all(|newest| belong.contains(newest))
        );
    }

    #[test]
    fn a_desktop_that_gives_way_to_newer_notices_settles() {
        let now = Instant::now();
        let mut presenters = Presenters::default();
        offer(&mut presenters, LAPTOP, now);
        let notices: Vec<_> = (0..=MAX_CARRIED_NOTICES)
            .map(|_| notice(Kind::Waiting))
            .collect();
        let snapshot = listed(&notices);
        for notice in &notices {
            presenters.show(LAPTOP, notice.clone(), now);
        }
        presenters.settle(&snapshot, |_| true, now);
        // Its window hasn't heard yet that the oldest gave way.
        let posted: Vec<_> = notices[1..].iter().map(|notice| notice.id).collect();
        for confirmed in [true, false] {
            let (belong, changed) =
                presenters.offer(LAPTOP, offered(LAPTOP, &posted), &snapshot, now);
            assert_eq!(changed, confirmed, "only the confirmations are news");
            assert_eq!(belong.len(), MAX_CARRIED_NOTICES);
            assert!(
                belong.contains(&notices[0]) && !belong.contains(&notices[MAX_CARRIED_NOTICES])
            );
            presenters.settle(&snapshot, |_| true, now);
        }
    }
}
