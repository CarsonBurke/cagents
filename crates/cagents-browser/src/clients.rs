//! The windows one browser host serves, and which of them each pane is in.
//!
//! Every window numbers its panes itself, so two windows use the same numbers.
//! The host gives each pane a number of its own and translates at its edge: a
//! request names only panes of the window that sent it, whatever number it
//! gives, and an event goes only to the window its pane is in, under the
//! number that window knows.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::{
    agent::Profile,
    protocol::{Event, PaneId, Request},
};

/// A window's connection to the host. Never used again within a host's life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClientId(u64);

/// Where a pane is: a window, and what that window calls it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Place {
    client: ClientId,
    pane: PaneId,
}

/// How far a window has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// Connected, and yet to say which version it is.
    Arriving,
    /// Shares the browser.
    Served,
    /// Of a version this host can't serve: it waits for the host to end.
    Waiting,
}

/// The windows connected, each with its `L`, the way to reach it.
#[derive(Debug)]
pub struct Clients<L> {
    links: BTreeMap<ClientId, (Standing, L)>,
    /// Those that closed their end, until the host acts on it.
    parted: BTreeSet<ClientId>,
    /// Where each of the host's panes is.
    places: HashMap<PaneId, Place>,
    /// The same the other way around.
    panes: HashMap<Place, PaneId>,
    /// The agent profiles each window runs panes in.
    profiles: HashMap<Profile, BTreeSet<ClientId>>,
    last_client: u64,
    last_pane: u64,
    last_opened: u64,
}

/// What a window that left had.
#[derive(Debug, PartialEq, Eq)]
pub struct Left {
    /// Its panes, by the host's numbers.
    pub panes: Vec<PaneId>,
    /// The agent profiles no window has a pane in any more.
    pub profiles: Vec<Profile>,
}

impl<L> Default for Clients<L> {
    fn default() -> Self {
        Self {
            links: BTreeMap::new(),
            parted: BTreeSet::new(),
            places: HashMap::new(),
            panes: HashMap::new(),
            profiles: HashMap::new(),
            last_client: 0,
            last_pane: 0,
            last_opened: 0,
        }
    }
}

impl<L> Clients<L> {
    pub fn join(&mut self, link: L) -> ClientId {
        self.last_client += 1;
        let client = ClientId(self.last_client);
        self.links.insert(client, (Standing::Arriving, link));
        client
    }

    /// `client` said it is of a version the host serves, or `serves` is false
    /// and it isn't. Whether it hadn't said so before.
    pub fn greeted(&mut self, client: ClientId, serves: bool) -> bool {
        match self.links.get_mut(&client) {
            Some((standing @ Standing::Arriving, _)) => {
                *standing = if serves {
                    Standing::Served
                } else {
                    Standing::Waiting
                };
                true
            }
            _ => false,
        }
    }

    /// Forgets `client`, whose panes are then in no window: what they say
    /// from now on goes nowhere.
    pub fn leave(&mut self, client: ClientId) -> Option<Left> {
        self.links.remove(&client)?;
        self.parted.remove(&client);
        let mut panes: Vec<_> = self
            .places
            .iter()
            .filter(|(_, place)| place.client == client)
            .map(|(pane, _)| *pane)
            .collect();
        panes.sort_unstable();
        for pane in &panes {
            self.closed(*pane);
        }
        let mut profiles: Vec<_> = self.profiles.keys().cloned().collect();
        profiles.retain(|profile| self.release(client, profile));
        profiles.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        Some(Left { panes, profiles })
    }

    /// Whether no window has the browser or is about to.
    pub fn is_idle(&self) -> bool {
        self.links
            .values()
            .all(|(standing, _)| *standing == Standing::Waiting)
    }

    /// `client` closed its end, on which the host has yet to act.
    pub fn parted(&mut self, client: ClientId) {
        if self.links.contains_key(&client) {
            self.parted.insert(client);
        }
    }

    /// Whether the host never acted on `client` closing its end, and no window
    /// that it serves, or that waits for its answer, is still there.
    pub fn is_stuck(&self, client: ClientId) -> bool {
        self.links.contains_key(&client)
            && self.links.iter().all(|(client, (standing, _))| {
                *standing == Standing::Waiting || self.parted.contains(client)
            })
    }

    /// Whether the host never acted on `client` closing its end. After long
    /// enough it hangs, for those still there too. Windows are let in only once
    /// CEF has started, so one that starts slowly isn't taken for it.
    pub fn is_hung(&self, client: ClientId) -> bool {
        self.links.contains_key(&client)
    }

    pub fn link(&self, client: ClientId) -> Option<&L> {
        self.links.get(&client).map(|(_, link)| link)
    }

    /// Every window served, the one that has been here longest first.
    pub fn served(&self) -> impl Iterator<Item = (ClientId, &L)> {
        self.links
            .iter()
            .filter(|(_, (standing, _))| *standing == Standing::Served)
            .map(|(client, (_, link))| (*client, link))
    }

    fn serves(&self, client: ClientId) -> bool {
        self.links
            .get(&client)
            .is_some_and(|(standing, _)| *standing == Standing::Served)
    }

    /// Every window's link, forgetting the windows.
    pub fn take(&mut self) -> Vec<L> {
        self.parted.clear();
        self.places.clear();
        self.panes.clear();
        self.profiles.clear();
        std::mem::take(&mut self.links)
            .into_values()
            .map(|(_, link)| link)
            .collect()
    }

    /// The host's number for the pane `client` opens as `pane`. None if it
    /// has one by that number, or the number is the host's to give.
    fn open(&mut self, client: ClientId, pane: PaneId) -> Option<PaneId> {
        let place = Place { client, pane };
        if pane.is_opened() || self.panes.contains_key(&place) {
            return None;
        }
        self.last_pane += 1;
        let pane = PaneId(self.last_pane);
        self.place(pane, place);
        Some(pane)
    }

    /// A pane for a window the page in `opener` opens, in the same window of
    /// cagents. That window knows it by the host's number: see
    /// [`PaneId::opened`].
    pub fn open_from(&mut self, opener: PaneId) -> Option<PaneId> {
        let client = self.places.get(&opener)?.client;
        self.last_opened += 1;
        let pane = PaneId::opened(self.last_opened);
        self.place(pane, Place { client, pane });
        Some(pane)
    }

    fn place(&mut self, pane: PaneId, place: Place) {
        self.places.insert(pane, place);
        self.panes.insert(place, pane);
    }

    /// Puts the host's panes `one` and `other` each in the other's window, under
    /// the number that window knows the other by.
    pub fn exchange(&mut self, one: PaneId, other: PaneId) {
        if let (Some(&at), Some(&to)) = (self.places.get(&one), self.places.get(&other)) {
            self.place(one, to);
            self.place(other, at);
        }
    }

    /// The host's `pane` is gone, and its window has been told.
    pub fn closed(&mut self, pane: PaneId) {
        if let Some(place) = self.places.remove(&pane) {
            self.panes.remove(&place);
        }
    }

    /// The window `pane` is in.
    pub fn client_of(&self, pane: PaneId) -> Option<ClientId> {
        self.places.get(&pane).map(|place| place.client)
    }

    /// `request` with the host's number for the pane `client` names, if it
    /// names one. None if `client` has no such pane, or asks for anything
    /// before it is served.
    pub fn received(&mut self, client: ClientId, mut request: Request) -> Option<Request> {
        if !self.serves(client) && !matches!(request, Request::Hello { .. }) {
            return None;
        }
        let opens = matches!(request, Request::Open { .. });
        if let Some(pane) = request.pane_mut() {
            *pane = if opens {
                self.open(client, *pane)?
            } else {
                *self.panes.get(&Place {
                    client,
                    pane: *pane,
                })?
            };
        }
        Some(request)
    }

    /// The window `event` is for, with the event as that window knows its
    /// panes. None for a pane in no window, and an event about no pane.
    pub fn addressed(&self, mut event: Event) -> Option<(&L, Event)> {
        let place = *self.places.get(&event.pane()?)?;
        if let Event::Popup {
            opened: Some(opened),
            ..
        } = &mut event
        {
            let at = self.places.get(&opened.pane)?;
            // A window's page opens only in the window it is in.
            if at.client != place.client {
                return None;
            }
            opened.pane = at.pane;
        }
        *event.pane_mut()? = place.pane;
        Some((self.link(place.client)?, event))
    }

    /// `client` runs a pane in `profile`.
    pub fn hold(&mut self, client: ClientId, profile: &Profile) {
        self.profiles
            .entry(profile.clone())
            .or_default()
            .insert(client);
    }

    /// `client` runs no pane in `profile` any more. Whether that left it to
    /// no window.
    pub fn release(&mut self, client: ClientId, profile: &Profile) -> bool {
        let Some(holders) = self.profiles.get_mut(profile) else {
            return false;
        };
        let held = holders.remove(&client);
        let last = held && holders.is_empty();
        if last {
            self.profiles.remove(profile);
        }
        last
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Opened, Size};

    fn open(pane: u64) -> Request {
        Request::Open {
            pane: PaneId(pane),
            url: "about:blank".into(),
            size: Size::new(1, 1),
            scale: 1.0,
            hidden: false,
            covered: false,
            focused: false,
            profile: None,
            browser: None,
            driven: false,
            software: false,
            scroll: None,
        }
    }

    fn served<L>(clients: &mut Clients<L>, link: L) -> ClientId {
        let client = clients.join(link);
        assert!(clients.greeted(client, true));
        client
    }

    fn close(pane: PaneId) -> Request {
        Request::Close { pane }
    }

    fn pane(request: Option<Request>) -> PaneId {
        *request.unwrap().pane_mut().unwrap()
    }

    #[test]
    fn windows_that_number_their_panes_alike_reach_only_their_own() {
        let mut clients = Clients::default();
        let (one, two) = (served(&mut clients, "one"), served(&mut clients, "two"));
        let first = pane(clients.received(one, open(1)));
        let second = pane(clients.received(two, open(1)));
        assert_ne!(first, second);
        assert_eq!(pane(clients.received(one, close(PaneId(1)))), first);
        assert_eq!(pane(clients.received(two, close(PaneId(1)))), second);
        // The host's own number for another window's pane names nothing here.
        let third = pane(clients.received(two, open(7)));
        assert_eq!(clients.received(one, close(third)), None);
        for (pane, link) in [(first, "one"), (second, "two")] {
            assert_eq!(
                clients.addressed(Event::Closed { pane }),
                Some((&link, Event::Closed { pane: PaneId(1) }))
            );
        }
    }

    #[test]
    fn exchanged_panes_are_each_the_other_windows() {
        let mut clients = Clients::default();
        let (one, two) = (served(&mut clients, "one"), served(&mut clients, "two"));
        let page = pane(clients.received(one, open(4)));
        let waits = pane(clients.received(two, open(9)));
        clients.exchange(page, waits);
        assert_eq!(pane(clients.received(two, close(PaneId(9)))), page);
        assert_eq!(pane(clients.received(one, close(PaneId(4)))), waits);
        assert_eq!(clients.client_of(page), Some(two));
        assert_eq!(
            clients.addressed(Event::Closed { pane: page }),
            Some((&"two", Event::Closed { pane: PaneId(9) }))
        );
    }

    #[test]
    fn a_window_a_page_opens_is_in_its_openers_window() {
        let mut clients = Clients::default();
        let (one, two) = (served(&mut clients, "one"), served(&mut clients, "two"));
        let opener = pane(clients.received(two, open(1)));
        let popup = clients.open_from(opener).unwrap();
        let said = clients.addressed(Event::Popup {
            pane: opener,
            url: None,
            background: false,
            opened: Some(Opened {
                pane: popup,
                window: true,
            }),
        });
        let Some((
            &"two",
            Event::Popup {
                pane: PaneId(1),
                opened: Some(opened),
                ..
            },
        )) = said
        else {
            panic!("{said:?}");
        };
        assert_eq!(pane(clients.received(two, close(opened.pane))), popup);
        assert_eq!(clients.received(one, close(opened.pane)), None);
        // Nor can a window claim such a number before the host gives it.
        let next = PaneId::opened(2);
        assert_eq!(clients.received(one, open(next.0)), None);
    }

    #[test]
    fn a_window_that_leaves_takes_only_its_panes() {
        let mut clients = Clients::default();
        let (one, two) = (served(&mut clients, "one"), served(&mut clients, "two"));
        let (a, b) = (
            pane(clients.received(one, open(1))),
            pane(clients.received(one, open(2))),
        );
        let popup = clients.open_from(b).unwrap();
        let kept = pane(clients.received(two, open(1)));
        let left = clients.leave(one).unwrap();
        assert_eq!(left.panes, [a, b, popup]);
        assert_eq!(clients.addressed(Event::Closed { pane: a }), None);
        assert_eq!(clients.received(one, open(3)), None, "it has left");
        assert_eq!(clients.leave(one), None);
        assert!(clients.addressed(Event::Closed { pane: kept }).is_some());
        assert!(!clients.is_idle());
        clients.leave(two);
        assert!(clients.is_idle());
    }

    #[test]
    fn a_closed_panes_number_can_be_opened_again() {
        let mut clients = Clients::default();
        let one = served(&mut clients, ());
        let first = pane(clients.received(one, open(1)));
        assert_eq!(clients.received(one, open(1)), None, "it is open");
        clients.closed(first);
        assert_eq!(clients.received(one, close(PaneId(1))), None);
        assert_ne!(pane(clients.received(one, open(1))), first);
    }

    #[test]
    fn a_profile_goes_when_the_last_window_lets_go_of_it() {
        let mut clients = Clients::default();
        let (one, two) = (served(&mut clients, ()), served(&mut clients, ()));
        let shared = Profile::new("shared").unwrap();
        let own = Profile::new("own").unwrap();
        clients.hold(one, &shared);
        clients.hold(one, &own);
        clients.hold(two, &shared);
        assert!(!clients.release(two, &own), "it never had it");
        assert_eq!(clients.leave(one).unwrap().profiles, [own]);
        assert!(clients.release(two, &shared));
        assert!(!clients.release(two, &shared));
    }

    #[test]
    fn a_window_has_the_browser_only_once_the_host_serves_its_version() {
        let mut clients = Clients::default();
        let one = clients.join("one");
        assert!(!clients.is_idle(), "it may be about to be served");
        assert_eq!(clients.received(one, open(1)), None);
        assert_eq!(clients.served().count(), 0);

        assert!(clients.greeted(one, false));
        assert!(!clients.greeted(one, true), "it said which it is");
        assert_eq!(clients.received(one, open(1)), None);
        assert_eq!(clients.served().count(), 0);
        assert!(clients.is_idle(), "it keeps no host running");

        let two = served(&mut clients, "two");
        assert!(clients.received(two, open(1)).is_some());
        assert_eq!(clients.served().collect::<Vec<_>>(), [(two, &"two")]);
        clients.leave(two);
        assert!(clients.is_idle());
    }

    #[test]
    fn a_host_is_stuck_once_no_window_is_there_and_it_does_not_notice() {
        let mut clients = Clients::default();
        let (one, two, late) = (clients.join(()), clients.join(()), clients.join(()));
        assert!(clients.greeted(one, true));
        assert!(clients.greeted(two, true));
        clients.parted(one);
        assert!(!clients.is_stuck(one), "two is still there");
        clients.parted(two);
        assert!(!clients.is_stuck(one), "one waits for its answer");
        clients.parted(late);
        assert!(clients.is_stuck(one));
        clients.leave(one);
        assert!(!clients.is_stuck(one), "it noticed");
        assert!(clients.is_stuck(two));
    }

    /// The window that started the host may still wait for its answer as another
    /// comes and goes.
    #[test]
    fn a_host_that_a_window_waits_for_is_not_stuck_but_may_hang() {
        let mut clients = Clients::default();
        let (starter, visitor) = (clients.join(()), clients.join(()));
        clients.parted(visitor);
        assert!(!clients.is_stuck(visitor));
        assert!(clients.is_hung(visitor), "it didn't notice");
        assert!(clients.greeted(starter, true));
        assert!(!clients.is_stuck(visitor));
        clients.leave(visitor);
        assert!(!clients.is_hung(visitor));
    }
}
