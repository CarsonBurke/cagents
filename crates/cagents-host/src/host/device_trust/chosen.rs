//! Which devices' prompts the automations here answer; see
//! [`crate::automations::prompts::devices`].
//!
//! Each link keeps what the person chose for its device and whom the device
//! last confirmed it lets answer. The two differ while the device is still to
//! be told. Linking a device again starts over with neither. So does a cagents
//! from before this, which leaves both out when it next writes the store.

use std::collections::{BTreeMap, BTreeSet};

use uuid::Uuid;

use super::*;
use crate::automations::prompts::{
    devices::{Device, Devices, Standing},
    remote::MAX_DECIDERS,
};
use crate::host::{automations::service::Moved, model::automation_prompts::Bot};

#[derive(Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Prompts {
    /// The automations here the person chose this device for, and which choice
    /// each is. The device never takes up again one that ended there.
    #[serde(default)]
    chosen: BTreeMap<Uuid, Uuid>,
    /// Those someone stopped on the device since. Only a person who means that
    /// device allows them again. They are kept for as long as the link, also of
    /// an automation that can't answer other devices meanwhile.
    #[serde(default)]
    stopped: BTreeSet<Uuid>,
    /// Whom the device last confirmed it lets answer.
    #[serde(default)]
    told: Vec<Decider>,
    /// The edit each automation last left what waited there for the person at,
    /// as one just turned on does. At any other it does so first.
    #[serde(default)]
    armed: BTreeMap<Uuid, u64>,
}

impl Prompts {
    pub(super) fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn standing(&self, automation: Uuid, every: bool) -> Standing {
        if self.stopped.contains(&automation) {
            Standing::Stopped
        } else if !self.chosen.contains_key(&automation) {
            if every {
                Standing::Unconfirmed
            } else {
                Standing::NotChosen
            }
        } else if self.told.iter().any(|told| told.automation == automation) {
            Standing::Allowed
        } else {
            Standing::Telling
        }
    }

    /// Those of `bots` the device should let answer.
    fn wanted(&self, bots: &[Bot]) -> Vec<Decider> {
        let wanted = bots.iter().filter_map(|bot| {
            Some(Decider {
                automation: bot.automation,
                name: bot.name.clone(),
                choice: *self.chosen.get(&bot.automation)?,
            })
        });
        wanted.collect()
    }

    /// Chooses the device for `automation`, unless it already is. It is the
    /// choice the device still knows, if any: should someone have stopped that
    /// one there, unheard here, the device says so.
    fn choose(&mut self, automation: Uuid) {
        if self.chosen.contains_key(&automation) {
            return;
        }
        let known = self.told.iter().find(|told| told.automation == automation);
        let choice = known.map_or_else(Uuid::new_v4, |told| told.choice);
        self.chosen.insert(automation, choice);
        // What waits there by now is the person's, as with a new choice.
        self.armed.remove(&automation);
    }
}

/// One device whose prompts the automations here answer, or that is still to
/// be told whom to give them to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) struct Followed {
    pub(in crate::host) device: String,
    pub(in crate::host) link: LinkId,
    /// The peer this computer is on it.
    pub(in crate::host) peer: Uuid,
    /// Whom it is to let answer.
    pub(in crate::host) deciders: Vec<Decider>,
    /// Whether it confirmed exactly those.
    pub(in crate::host) told: bool,
}

/// How far a device got with what the person chose for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::host) struct Progress {
    /// Whom it last confirmed it lets answer.
    pub(in crate::host) told: Vec<Decider>,
    /// See [`Prompts::armed`].
    pub(in crate::host) armed: BTreeMap<Uuid, u64>,
}

impl Store {
    /// See [`note_moves`]; whether anything changed.
    fn note_moves(&mut self, moved: &[Moved]) -> bool {
        let mut any = false;
        for link in &mut self.links {
            for Moved { id, from, to } in moved {
                if let Some(armed) = link.prompts.armed.get_mut(id).filter(|at| **at == *from) {
                    *armed = *to;
                    any = true;
                }
            }
        }
        any
    }

    pub(super) fn prompt_devices(&self, automation: Uuid) -> Devices {
        let every = self.every_device.contains(&automation);
        let devices = self.links.iter().map(|link| Device {
            device: link.device.clone(),
            standing: link.prompts.standing(automation, every),
            connection: None,
        });
        Devices {
            every,
            devices: devices.collect(),
        }
    }

    pub(super) fn choose(
        &mut self,
        automation: Uuid,
        every: bool,
        devices: &[String],
        again: &[String],
    ) -> Result<(), String> {
        let mut named = devices.iter().chain(again);
        if let Some(unlinked) = named.find(|device| self.link(device).is_none()) {
            return Err(format!(
                "{unlinked} is not linked to this computer. `cagents device list` shows the devices that are."
            ));
        }
        for link in &mut self.links {
            let prompts = &mut link.prompts;
            if again.contains(&link.device) {
                prompts.stopped.remove(&automation);
            } else if prompts.stopped.contains(&automation) {
                continue;
            }
            if devices.contains(&link.device) || again.contains(&link.device) {
                if prompts.chosen.len() >= MAX_DECIDERS && !prompts.chosen.contains_key(&automation)
                {
                    return Err(format!(
                        "At most {MAX_DECIDERS} bots can answer the prompts on {}",
                        link.device
                    ));
                }
                prompts.choose(automation);
            } else {
                prompts.chosen.remove(&automation);
            }
        }
        if every {
            self.every_device.insert(automation);
        } else {
            self.every_device.remove(&automation);
        }
        Ok(())
    }

    /// Gives `device`, which a person linked, to each of `bots` that answers
    /// every device, and returns those it did.
    pub(super) fn cover(&mut self, device: &str, bots: &[Bot]) -> Vec<Bot> {
        let every = &self.every_device;
        let Some(link) = self.links.iter_mut().find(|link| link.device == device) else {
            return Vec::new();
        };
        let prompts = &mut link.prompts;
        for bot in bots {
            if every.contains(&bot.automation)
                && !prompts.stopped.contains(&bot.automation)
                && prompts.chosen.len() < MAX_DECIDERS
            {
                prompts.choose(bot.automation);
            }
        }
        let covered = bots.iter().filter(|bot| {
            every.contains(&bot.automation) && prompts.chosen.contains_key(&bot.automation)
        });
        covered.cloned().collect()
    }

    /// Forgets what was chosen for any automation but `bots`, the ones that
    /// can answer other devices' prompts. One that can again later starts over,
    /// but for the devices it was stopped on.
    fn keep_only(&mut self, bots: &[Bot]) -> bool {
        let is = |id: &Uuid| bots.iter().any(|bot| bot.automation == *id);
        let count = |store: &Self| {
            let of = |link: &StoredLink| link.prompts.chosen.len();
            store.every_device.len() + store.links.iter().map(of).sum::<usize>()
        };
        let before = count(self);
        self.every_device.retain(is);
        for link in &mut self.links {
            link.prompts.chosen.retain(|id, _| is(id));
            link.prompts.armed.retain(|id, _| is(id));
        }
        count(self) != before
    }

    fn follows(&self, bots: &[Bot]) -> Vec<Followed> {
        let follows = self.links.iter().filter_map(|link| {
            let wanted = link.prompts.wanted(bots);
            let told = link.prompts.told == wanted;
            (!told || !wanted.is_empty()).then(|| Followed {
                device: link.device.clone(),
                link: link.id(),
                peer: link.peer,
                deciders: wanted,
                told,
            })
        });
        follows.collect()
    }

    /// The prompts of the device linked as `link`, unless it was linked again.
    fn prompts_of(&mut self, device: &str, link: LinkId) -> Option<&mut Prompts> {
        let mut links = self.links.iter_mut();
        links
            .find(|stored| stored.device == device && stored.id() == link)
            .map(|stored| &mut stored.prompts)
    }

    fn note_told(&mut self, device: &str, link: LinkId, deciders: Vec<Decider>) {
        let Some(prompts) = self.prompts_of(device, link) else {
            return;
        };
        let before = std::mem::replace(&mut prompts.told, deciders);
        // One this ended there, chosen again meanwhile, has to be another.
        for Decider {
            automation, choice, ..
        } in before
        {
            if prompts.chosen.get(&automation) == Some(&choice)
                && !prompts.told.iter().any(|told| told.choice == choice)
            {
                prompts.chosen.insert(automation, Uuid::new_v4());
            }
        }
    }

    /// The device ended the choices of `ended`. Any the person made since are
    /// still to be told.
    fn note_stopped(&mut self, device: &str, link: LinkId, ended: &[Decider]) {
        let Some(prompts) = self.prompts_of(device, link) else {
            return;
        };
        for Decider {
            automation, choice, ..
        } in ended
        {
            prompts.told.retain(|told| told.choice != *choice);
            if prompts.chosen.get(automation) == Some(choice) {
                prompts.chosen.remove(automation);
                prompts.stopped.insert(*automation);
            }
        }
    }
}

fn change<T>(apply: impl FnOnce(&mut Store) -> Result<T, String>) -> Result<T, ProtocolError> {
    let path = store_path().map_err(store_failed)?;
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let mut store = Store::load(&path).map_err(store_failed)?;
    let changed = apply(&mut store).map_err(unavailable)?;
    store.save(&path).map_err(store_failed)?;
    Ok(changed)
}

fn stored() -> Result<Store, ProtocolError> {
    let path = store_path().map_err(store_failed)?;
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    Store::load(&path).map_err(store_failed)
}

pub(in crate::host) fn prompt_devices(automation: Uuid) -> Result<Devices, ProtocolError> {
    Ok(stored()?.prompt_devices(automation))
}

pub(in crate::host) fn choose_prompt_devices(
    automation: Uuid,
    every: bool,
    devices: &[String],
    again: &[String],
) -> Result<Devices, ProtocolError> {
    change(|store| {
        store.choose(automation, every, devices, again)?;
        Ok(store.prompt_devices(automation))
    })
}

/// Those of `bots` that answer every device.
pub(in crate::host) fn answering_every_device(
    mut bots: Vec<Bot>,
) -> Result<Vec<Bot>, ProtocolError> {
    let store = stored()?;
    bots.retain(|bot| store.every_device.contains(&bot.automation));
    Ok(bots)
}

pub(in crate::host) fn cover_device(device: &str, bots: &[Bot]) -> Result<Vec<Bot>, ProtocolError> {
    change(|store| Ok(store.cover(device, bots)))
}

/// The devices to follow for `bots`, all the automations here that can
/// answer other devices' prompts.
pub(in crate::host) fn followed_devices(bots: &[Bot]) -> Result<Vec<Followed>, ProtocolError> {
    let mut store = stored()?;
    if store.keep_only(bots) {
        return change(|store| {
            store.keep_only(bots);
            Ok(store.follows(bots))
        });
    }
    Ok(store.follows(bots))
}

pub(in crate::host) fn told_deciders(
    device: &str,
    link: LinkId,
    deciders: Vec<Decider>,
) -> Result<(), ProtocolError> {
    change(|store| {
        store.note_told(device, link, deciders);
        Ok(())
    })
}

/// How far `device`, linked as `link`, got; `None` once it is linked otherwise.
pub(in crate::host) fn prompt_progress(
    device: &str,
    link: LinkId,
) -> Result<Option<Progress>, ProtocolError> {
    let mut store = stored()?;
    Ok(store.prompts_of(device, link).map(|prompts| Progress {
        told: prompts.told.clone(),
        armed: prompts.armed.clone(),
    }))
}

/// Keeps that `automation` left what waited on `device` for the person as it
/// was turned on, or changed, to its edit `revision`.
pub(in crate::host) fn armed_on_device(
    device: &str,
    link: LinkId,
    automation: Uuid,
    revision: u64,
) -> Result<(), ProtocolError> {
    change(|store| {
        if let Some(prompts) = store.prompts_of(device, link) {
            prompts.armed.insert(automation, revision);
        }
        Ok(())
    })
}

/// Has each automation that `moved` to an open project go on with the devices
/// as the edit it now is, which left nothing new for the person.
pub(in crate::host) fn note_moves(moved: &[Moved]) -> Result<(), ProtocolError> {
    if !stored()?.note_moves(moved) {
        return Ok(());
    }
    change(|store| {
        store.note_moves(moved);
        Ok(())
    })
}

pub(in crate::host) fn stopped_on_device(
    device: &str,
    link: LinkId,
    ended: &[Decider],
) -> Result<(), ProtocolError> {
    change(|store| {
        store.note_stopped(device, link, ended);
        Ok(())
    })
}

/// The proof for `nonce` from `device`, by the link `expected` alone, that asks
/// for its prompts: signed only while the person has it chosen for one.
pub(in crate::host) fn sign_prompts(
    device: &str,
    expected: LinkId,
    nonce: &[u8; SECRET_BYTES],
) -> Result<SignedRelay, ProtocolError> {
    let store = stored()?;
    let link = store
        .link(device)
        .filter(|link| !link.prompts.chosen.is_empty())
        .ok_or_else(|| denied(format!("No bot here may answer the prompts on {device}")))?;
    link.sign(expected, nonce)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot(id: u128) -> Bot {
        Bot {
            automation: Uuid::from_u128(id),
            name: format!("Bot {id}"),
        }
    }

    fn link(store: &mut Store, device: &str) -> LinkId {
        let save = Request::SaveLink {
            device: device.into(),
            peer: Uuid::new_v4(),
            key: LinkKey::generate().unwrap(),
            agents_allowed: false,
        };
        store.apply(save).unwrap();
        store.link(device).unwrap().id()
    }

    fn standing(store: &Store, device: &str) -> Standing {
        let devices = store.prompt_devices(Uuid::from_u128(1)).devices;
        let mut devices = devices.into_iter();
        devices.find(|row| row.device == device).unwrap().standing
    }

    #[test]
    fn a_device_is_followed_once_a_person_chose_it_and_told_when_that_changes() {
        let (bot, mut store) = (bot(1), Store::default());
        let laptop = link(&mut store, "laptop");
        link(&mut store, "desktop");
        let deciders = std::slice::from_ref(&bot);
        assert_eq!(store.follows(deciders), []);
        let unknown = store.choose(bot.automation, false, &["elsewhere".into()], &[]);
        let why = unknown.unwrap_err();
        assert!(
            why.contains("device list") && !why.contains("allow-agents"),
            "{why}"
        );

        store
            .choose(bot.automation, false, &["laptop".into()], &[])
            .unwrap();
        assert_eq!(standing(&store, "laptop"), Standing::Telling);
        assert_eq!(standing(&store, "desktop"), Standing::NotChosen);
        let [followed] = &store.follows(deciders)[..] else {
            panic!("only the laptop was chosen");
        };
        assert!(!followed.told);
        store.note_told("laptop", laptop, followed.deciders.clone());
        assert_eq!(standing(&store, "laptop"), Standing::Allowed);
        assert!(store.follows(deciders)[0].told);

        // It is told a new name, and that it was unchosen, until it said so.
        let renamed = Bot {
            name: "Renamed".into(),
            ..bot.clone()
        };
        assert!(!store.follows(&[renamed])[0].told);
        store.choose(bot.automation, false, &[], &[]).unwrap();
        let [followed] = &store.follows(deciders)[..] else {
            panic!("the laptop wasn't told");
        };
        assert_eq!((followed.told, &followed.deciders[..]), (false, &[][..]));
        store.note_told("laptop", laptop, Vec::new());
        assert_eq!(store.follows(deciders), []);
    }

    #[test]
    fn stopping_it_on_the_device_holds_until_the_device_is_chosen_again() {
        let (bot, mut store) = (bot(1), Store::default());
        let laptop = link(&mut store, "laptop");
        let deciders = std::slice::from_ref(&bot);
        store
            .choose(bot.automation, true, &["laptop".into()], &[])
            .unwrap();
        // Its answer to being told never arrived: it is stopped all the same.
        let first = store.follows(deciders)[0].deciders.clone();
        store.note_stopped("laptop", laptop, &first);
        assert_eq!(standing(&store, "laptop"), Standing::Stopped);
        assert_eq!(store.follows(deciders), []);

        // Every device doesn't turn it back on, whoever asks.
        assert_eq!(store.cover("laptop", deciders), []);
        // Nor do devices read before the stop, or an automation that couldn't
        // answer elsewhere for a while.
        let all = ["laptop".into()];
        store.choose(bot.automation, true, &all, &[]).unwrap();
        assert_eq!(standing(&store, "laptop"), Standing::Stopped);
        store.keep_only(&[]);
        store.choose(bot.automation, true, &all, &[]).unwrap();
        assert_eq!(standing(&store, "laptop"), Standing::Stopped);
        store.choose(bot.automation, false, &[], &all).unwrap();
        assert_eq!(standing(&store, "laptop"), Standing::Telling);

        // That is another choice, which hearing late of the first's end leaves.
        let second = store.follows(deciders)[0].deciders.clone();
        assert_ne!(first[0].choice, second[0].choice);
        store.note_stopped("laptop", laptop, &first);
        assert_eq!(standing(&store, "laptop"), Standing::Telling);
        store.note_told("laptop", laptop, second.clone());
        assert_eq!(standing(&store, "laptop"), Standing::Allowed);

        // Saving the same devices again keeps it, and so tells nothing.
        store.choose(bot.automation, true, &all, &[]).unwrap();
        assert!(store.follows(deciders)[0].told);
        assert_eq!(store.follows(deciders)[0].deciders, second);
    }

    #[test]
    fn a_stop_not_heard_of_is_learned_once_the_device_is_chosen_again() {
        let (bot, mut store) = (bot(1), Store::default());
        let laptop = link(&mut store, "laptop");
        let deciders = std::slice::from_ref(&bot);
        let all = ["laptop".into()];
        let choose = |store: &mut Store, devices: &[String]| {
            store.choose(bot.automation, true, devices, &[]).unwrap();
        };
        choose(&mut store, &all);
        let first = store.follows(deciders)[0].deciders.clone();
        store.note_told("laptop", laptop, first.clone());
        store.prompts_of("laptop", laptop).unwrap().armed = [(bot.automation, 1)].into();

        // Out of reach, it was let go and chosen again: it is asked about the
        // choice it knows, and gives none of what waited meanwhile.
        choose(&mut store, &[]);
        choose(&mut store, &all);
        assert_eq!(store.follows(deciders)[0].deciders, first);
        assert!(store.prompts_of("laptop", laptop).unwrap().armed.is_empty());
        store.note_stopped("laptop", laptop, &first);
        assert_eq!(standing(&store, "laptop"), Standing::Stopped);

        // One that hears of the first change after the second was asked to end
        // that choice, and nobody stopped anything.
        store.choose(bot.automation, true, &[], &all).unwrap();
        let second = store.follows(deciders)[0].deciders.clone();
        assert_ne!(second, first);
        store.note_told("laptop", laptop, second.clone());
        choose(&mut store, &[]);
        choose(&mut store, &all);
        store.note_told("laptop", laptop, Vec::new());
        assert_ne!(store.follows(deciders)[0].deciders, second);
        assert_eq!(standing(&store, "laptop"), Standing::Telling);
    }

    #[test]
    fn every_device_takes_in_only_what_a_person_links() {
        let (bot, other, mut store) = (bot(1), bot(2), Store::default());
        store.choose(bot.automation, true, &[], &[]).unwrap();
        let deciders = [bot.clone(), other];
        let first = link(&mut store, "laptop");
        assert_eq!(standing(&store, "laptop"), Standing::Unconfirmed);
        assert_eq!(store.follows(&deciders), []);
        assert_eq!(store.cover("laptop", &deciders), [bot.clone()]);
        let covered = store.follows(&deciders)[0].deciders.clone();
        store.note_told("laptop", first, covered.clone());

        // Linked again, by whoever, it starts over; and what was on its way for
        // the earlier link changes nothing.
        link(&mut store, "laptop");
        assert_eq!(standing(&store, "laptop"), Standing::Unconfirmed);
        store.note_told("laptop", first, covered);
        assert_eq!(standing(&store, "laptop"), Standing::Unconfirmed);

        // An automation that can no longer answer elsewhere starts over too.
        store.cover("laptop", &deciders);
        assert!(store.keep_only(&deciders[1..]));
        let none = store.prompt_devices(bot.automation);
        assert!(!none.every);
        assert_eq!(standing(&store, "laptop"), Standing::NotChosen);
        assert!(!store.keep_only(&deciders[1..]));
    }

    #[test]
    fn a_link_without_prompts_is_stored_as_before() {
        let mut store = Store::default();
        link(&mut store, "laptop");
        let text = serde_json::to_string(&store).unwrap();
        assert!(
            !text.contains("prompts") && !text.contains("every_device"),
            "{text}"
        );
        store
            .choose(Uuid::from_u128(1), true, &["laptop".into()], &[])
            .unwrap();
        let text = serde_json::to_string(&store).unwrap();
        let read: Store = serde_json::from_str(&text).unwrap();
        assert_eq!(standing(&read, "laptop"), Standing::Telling);
    }

    #[test]
    fn one_that_moved_to_an_open_project_leaves_nothing_new_for_the_person() {
        let (bot, mut store) = (bot(1), Store::default());
        let laptop = link(&mut store, "laptop");
        let armed = |store: &mut Store, at| {
            let prompts = store.prompts_of("laptop", laptop).unwrap();
            prompts.armed.insert(bot.automation, at);
        };
        let moved = [Moved {
            id: bot.automation,
            from: 3,
            to: 4,
        }];
        let at =
            |store: &mut Store| store.prompts_of("laptop", laptop).unwrap().armed[&bot.automation];
        armed(&mut store, 3);
        assert!(store.note_moves(&moved));
        assert_eq!(at(&mut store), 4);
        assert!(!store.note_moves(&moved));
        // One edited since it was last on there still has to.
        armed(&mut store, 2);
        assert!(!store.note_moves(&moved));
        assert_eq!(at(&mut store), 2);
    }
}
