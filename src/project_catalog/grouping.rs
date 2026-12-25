//! Which checkouts to show as one project.
//!
//! What the person said comes first. Projects they linked are together
//! whatever the evidence says, and a checkout they separated never joins
//! anything by itself again. Only the rest is matched, by [`OriginIdentity`]
//! and only where both histories are known and go back to a common commit.
//! What can't be told is left for the person to link.
//!
//! A group says what to list together and nothing else. Each checkout in it
//! still names its own device, and an action takes the path from the one it
//! is for.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::{
    Catalog, Location,
    origin::{OriginIdentity, Unproven},
};
use crate::device::DeviceId;

/// The commits without a parent that a checkout's branches, and `origin`'s
/// as last fetched, go back to. A match needs one in common, as a name can
/// pass to another repository, but it is never enough: forks, mirrors and
/// copies of a template share theirs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum History {
    /// Not read yet, or reading it failed. Nothing is matched until it is, so
    /// that no match has to be taken back a moment later.
    Unread,
    /// A shallow clone, whose oldest commits only look like the first.
    Shallow,
    /// Every one of them, as full object IDs. None in an empty repository.
    Complete(BTreeSet<String>),
}

impl History {
    /// Whether these are known to go back to a common commit.
    fn agrees(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Complete(one), Self::Complete(other)) => !one.is_disjoint(other),
            _ => false,
        }
    }

    /// Whether these can't be the same repository, as when one was deleted
    /// and another made under its name.
    fn contradicts(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Complete(one), Self::Complete(other)) => {
                !one.is_empty() && !other.is_empty() && one.is_disjoint(other)
            }
            _ => false,
        }
    }
}

/// A project as its own computer describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkout {
    /// One that its computer couldn't list has a relative path, as no project
    /// does, and counts as closed.
    pub location: Location,
    /// Whether the person closed it there. It is still a clone somebody has,
    /// so it leaves a second one in doubt, but nothing is listed with it.
    pub closed: bool,
    pub origin: Result<OriginIdentity, Unproven>,
    pub history: History,
}

impl Checkout {
    fn contradicts(&self, other: &Self) -> bool {
        self.origin.is_ok()
            && self.origin == other.origin
            && self.history.contradicts(&other.history)
    }

    /// Whether this can be another clone of `clone`'s repository though its
    /// address doesn't say so, and its history has to tell.
    fn leaves_in_doubt(&self, clone: &Self) -> bool {
        match (&self.origin, &clone.origin) {
            (Ok(origin), Ok(other)) => origin.may_be_renamed(other),
            (Err(reason), Ok(_)) => reason.leaves_it_to_history(),
            (_, Err(_)) => false,
        }
    }

    /// Whether this is a second clone of `clone`'s repository as far as anyone
    /// can tell. One that has a repository's name needs a commit in common for
    /// that. One without is a second clone until its history says otherwise,
    /// which a shallow one's never does.
    fn may_be_second(&self, clone: &Self) -> bool {
        self.leaves_in_doubt(clone)
            && match (&self.history, &clone.history) {
                (History::Complete(one), History::Complete(other)) => !one.is_disjoint(other),
                (History::Shallow, _) => self.origin.is_err(),
                _ => true,
            }
    }
}

/// The checkouts of each repository that are the only one of it among their
/// device's projects, as far as their addresses say: no other project there is,
/// or may be, a second clone. Whether one [`leaves_in_doubt`] is left to its
/// history.
///
/// [`leaves_in_doubt`]: Checkout::leaves_in_doubt
fn sole_checkouts(observed: &[Checkout]) -> impl Iterator<Item = Vec<&Checkout>> {
    let mut unproven = HashMap::<DeviceId, Vec<&Unproven>>::new();
    for checkout in observed {
        if let Err(reason) = &checkout.origin {
            unproven
                .entry(checkout.location.device)
                .or_default()
                .push(reason);
        }
    }
    let mut clones = BTreeMap::<&OriginIdentity, BTreeMap<DeviceId, Vec<&Checkout>>>::new();
    for checkout in observed {
        let device = checkout.location.device;
        if let Ok(origin) = &checkout.origin
            && !unproven
                .get(&device)
                .is_some_and(|reasons| reasons.iter().any(|reason| reason.may_be(origin)))
        {
            clones
                .entry(origin)
                .or_default()
                .entry(device)
                .or_default()
                .push(checkout);
        }
    }
    clones.into_values().map(|devices| {
        devices
            .into_values()
            .filter_map(|clones| match clones[..] {
                [only] if !only.closed => Some(only),
                _ => None,
            })
            .collect()
    })
}

impl Catalog {
    /// Whether the person took `location` out of a project, so that only they
    /// put it in one again.
    fn separated(&self, location: &Location) -> bool {
        self.declined
            .iter()
            .any(|declined| declined.location == *location)
    }

    /// Whether the person took `location`, or one it is linked with, out of a
    /// project, so that nothing joins it by itself.
    fn kept_apart(&self, location: &Location) -> bool {
        match self.claimed(location) {
            Some(project) => project.locations().any(|held| self.separated(held)),
            None => self.separated(location),
        }
    }

    /// The checkouts whose history [`groups`](Self::groups) needs before it can
    /// say which are one project: those of a repository that checkouts on two
    /// devices would be joined for, and of the others there that can be a second
    /// clone of it. Reading one can walk every commit, so it is asked of no
    /// others. No history changes what is needed: it would be asked for and
    /// dropped in turn.
    pub fn needs_history(&self, observed: &[Checkout]) -> BTreeSet<Location> {
        let mut needed = HashSet::<&OriginIdentity>::new();
        let mut joining = Vec::new();
        for clones in sole_checkouts(observed) {
            let joinable: Vec<&Checkout> = clones
                .into_iter()
                .filter(|checkout| !self.kept_apart(&checkout.location))
                .collect();
            let Some(&first) = joinable.first() else {
                continue;
            };
            let project = self.claimed(&first.location);
            // Those the person linked are together already.
            let apart = joinable[1..]
                .iter()
                .any(|other| !project.is_some_and(|project| project.holds(&other.location)));
            if apart {
                needed.extend(&first.origin);
                joining.extend(joinable);
            }
        }
        observed
            .iter()
            .filter(|checkout| {
                let decides = !checkout.closed
                    && checkout
                        .origin
                        .as_ref()
                        .is_ok_and(|origin| needed.contains(origin));
                // Its computer reads one it couldn't list without being asked.
                decides
                    || checkout.location.path.is_absolute()
                        && joining.iter().any(|clone| {
                            clone.location.device == checkout.location.device
                                && checkout.leaves_in_doubt(clone)
                        })
            })
            .map(|checkout| checkout.location.clone())
            .collect()
    }

    /// The checkouts to show as one project, for each project with more than
    /// one. `observed` has every project of every device that has said what
    /// its projects are, each once. The result doesn't depend on its order.
    ///
    /// A project the person linked is listed whole, also with checkouts that
    /// aren't observed now. Others join it if they match one of its
    /// checkouts, unless the person separated any of them. When a match would
    /// put two checkouts of one device together, or two whose histories
    /// contradict each other, all it would join stay apart.
    pub fn groups(&self, observed: &[Checkout]) -> Vec<BTreeSet<Location>> {
        // What is together already: each linked project, and each other
        // checkout alone.
        let mut units: Vec<BTreeSet<&Location>> = self
            .projects
            .iter()
            .filter(|project| project.spans_devices())
            .map(|project| project.locations().collect())
            .collect();
        let linked: HashSet<&Location> = units.iter().flatten().copied().collect();
        units.extend(
            observed
                .iter()
                .filter(|checkout| !checkout.closed)
                .map(|checkout| &checkout.location)
                .filter(|location| !linked.contains(location))
                .map(|location| BTreeSet::from([location])),
        );
        let unit_of: HashMap<&Location, usize> = units
            .iter()
            .enumerate()
            .flat_map(|(unit, locations)| locations.iter().map(move |location| (*location, unit)))
            .collect();
        let matchable: Vec<bool> = units
            .iter()
            .map(|unit| !unit.iter().any(|location| self.separated(location)))
            .collect();

        // The unit each one is joined to, at first itself.
        let mut joined: Vec<usize> = (0..units.len()).collect();
        let mut on = HashMap::<DeviceId, Vec<&Checkout>>::new();
        for checkout in observed {
            on.entry(checkout.location.device)
                .or_default()
                .push(checkout);
        }
        for mut clones in sole_checkouts(observed) {
            if clones.len() < 2 {
                continue;
            }
            clones.retain(|clone| {
                !on[&clone.location.device]
                    .iter()
                    .any(|other| other.may_be_second(clone))
            });
            for (index, one) in clones.iter().enumerate() {
                for other in &clones[index + 1..] {
                    let (to, from) = (unit_of[&one.location], unit_of[&other.location]);
                    if matchable[to] && matchable[from] && one.history.agrees(&other.history) {
                        let (to, from) = (joined[to], joined[from]);
                        for unit in &mut joined {
                            if *unit == from {
                                *unit = to;
                            }
                        }
                    }
                }
            }
        }
        let mut matches = BTreeMap::<usize, Vec<usize>>::new();
        for (unit, &to) in joined.iter().enumerate() {
            matches.entry(to).or_default().push(unit);
        }

        let evidence: HashMap<&Location, &Checkout> = observed
            .iter()
            .map(|checkout| (&checkout.location, checkout))
            .collect();
        let mut groups = Vec::new();
        for joined in matches.into_values() {
            let group: BTreeSet<&Location> = joined
                .iter()
                .flat_map(|&unit| units[unit].iter().copied())
                .collect();
            if joined.len() == 1 || is_one_project(&group, &evidence) {
                groups.push(group);
            } else {
                groups.extend(joined.iter().map(|&unit| units[unit].clone()));
            }
        }
        let mut groups: Vec<BTreeSet<Location>> = groups
            .into_iter()
            .filter(|group| group.len() > 1)
            .map(|group| group.into_iter().cloned().collect())
            .collect();
        groups.sort();
        groups
    }
}

/// Whether what matching joined holds together: one checkout per device, and
/// none that contradicts another.
fn is_one_project(group: &BTreeSet<&Location>, evidence: &HashMap<&Location, &Checkout>) -> bool {
    let devices: HashSet<DeviceId> = group.iter().map(|location| location.device).collect();
    let known: Vec<&Checkout> = group
        .iter()
        .filter_map(|location| evidence.get(location).copied())
        .collect();
    devices.len() == group.len()
        && !known.iter().enumerate().any(|(index, one)| {
            known[index + 1..]
                .iter()
                .any(|other| one.contradicts(other))
        })
}

#[cfg(test)]
mod tests;
