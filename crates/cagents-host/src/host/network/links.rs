//! The linked computers: when each is called, and how far it is.

use std::{
    io,
    time::{Duration, Instant, SystemTime},
};

use crate::{
    device::{Call, Device, Ended, Heard, Linked},
    install::{
        Target,
        network::{Ask, Standing, Status, Talk, Turn, computer, pause},
    },
    update::face::Computer,
};

/// How long a computer may take to say its first word, a login included. One
/// that takes longer isn't there.
const FIRST_WORD: Duration = Duration::from_secs(40);
/// How long it may then say nothing new while it is at it.
const SILENCE: Duration = Duration::from_secs(10 * 60);
/// How often one that is ready is asked whether it has gone on by itself,
/// which this computer then follows, and how long what it said counts for that.
const READY: Duration = Duration::from_secs(15 * 60);
/// How often one that can't is asked whether it still can't.
const CANT: Duration = Duration::from_secs(60 * 60);

/// What carries the questions of one conversation. Dropping it ends that.
pub(super) trait Line: Send {
    /// An error means that it has ended, which is heard as well.
    fn ask(&mut self, ask: &Ask) -> io::Result<()>;
}

impl Line for Call {
    fn ask(&mut self, ask: &Ask) -> io::Result<()> {
        Call::ask(self, ask)
    }
}

/// Begins a conversation, whose answers come back under its number.
pub(super) type Dial = Box<dyn FnMut(u64, &Device) -> io::Result<Box<dyn Line>> + Send>;

pub(super) struct Links {
    /// The name of this computer.
    by: String,
    dial: Dial,
    links: Vec<Link>,
    /// The number of the last conversation.
    last: u64,
}

struct Link {
    linked: Linked,
    /// What is asked of it, the first first.
    aims: Vec<Target>,
    talking: Option<Talking>,
    /// What it last said of itself, and when.
    there: Option<(Status, Instant)>,
    standing: Option<Standing>,
    /// Under which of its names it is called.
    way: usize,
    /// What came of those names that didn't reach it, one after the other.
    missed: Vec<Standing>,
    /// It wasn't there under one of them when all were last tried.
    away: bool,
    /// How many conversations in a row led to nothing.
    tries: usize,
    /// How far the last one got.
    got: (Option<Status>, Option<&'static str>),
    /// When it is called next; none while it talks or if that is no use.
    next: Option<Instant>,
    /// Nothing more has to be asked of it for these aims.
    finished: bool,
    /// When a window or command last reached it, as far as was seen.
    reached: Option<SystemTime>,
}

struct Talking {
    number: u64,
    line: Box<dyn Line>,
    talk: Talk,
    begun: Instant,
    heard: Option<Instant>,
}

impl Links {
    pub(super) fn new(by: String, dial: Dial) -> Self {
        Self {
            by,
            dial,
            links: Vec::new(),
            last: 0,
        }
    }

    /// Goes on with these computers and what is asked of each. One the person
    /// updates apart is never called.
    pub(super) fn aim(&mut self, asked: Vec<(Linked, Vec<Target>)>, now: Instant) {
        let mut before = std::mem::take(&mut self.links);
        for (linked, aims) in asked {
            let known = before
                .iter()
                .position(|link| link.linked.device == linked.device);
            let mut link = match known {
                Some(at) => before.swap_remove(at),
                None => Link::new(linked.clone()),
            };
            link.linked = linked;
            let aims = if link.linked.together {
                aims
            } else {
                Vec::new()
            };
            link.aim(aims, now);
            self.links.push(link);
        }
    }

    /// Takes in what was heard in the conversation `number`. One that this side
    /// has ended already no longer counts.
    pub(super) fn hear(&mut self, number: u64, heard: Heard, now: Instant) {
        let link = self
            .links
            .iter_mut()
            .find(|link| link.talking.as_ref().is_some_and(|it| it.number == number));
        if let Some(link) = link {
            link.hear(heard, now);
        }
    }

    /// Calls whom it is time to call, and gives up on whom it isn't worth
    /// waiting for. `reached` tells when a window last reached a computer.
    pub(super) fn tick(&mut self, now: Instant, reached: impl Fn(&Device) -> Option<SystemTime>) {
        for link in &mut self.links {
            if let Some(talking) = &link.talking {
                let late = match talking.heard {
                    None => now.duration_since(talking.begun) > FIRST_WORD,
                    Some(heard) => now.duration_since(heard) > SILENCE,
                };
                if !late {
                    continue;
                }
                link.ended(Ended::Away, now);
            }
            let Some(next) = link.next else {
                continue;
            };
            let reached = link.names().filter_map(&reached).max();
            let is_back = reached > link.reached && link.is_away();
            link.reached = reached.max(link.reached);
            if next > now && !is_back {
                continue;
            }
            self.last += 1;
            let talk = Talk::new(&self.by, link.aims.clone());
            match (self.dial)(self.last, link.called()) {
                Ok(mut line) => {
                    // One that can't be asked any more says so itself.
                    let _ = line.ask(&talk.begin());
                    link.next = None;
                    link.talking = Some(Talking {
                        number: self.last,
                        line,
                        talk,
                        begun: now,
                        heard: None,
                    });
                }
                Err(error) => {
                    let why = format!("It can't be reached: {error}");
                    link.standing = Some(Standing::new(computer::CANT, Some(why)));
                    link.again(now);
                }
            }
        }
    }

    /// Calls everybody at once who still has something to do. This computer
    /// slept, so nothing comes of the conversations from before.
    pub(super) fn wake(&mut self, now: Instant) {
        for link in &mut self.links {
            if link.talking.take().is_some() {
                link.next = Some(now);
            }
        }
        self.try_again(now);
    }

    /// Calls everybody at once who would be called later, as somebody may be
    /// there on the network this computer has joined.
    pub(super) fn try_again(&mut self, now: Instant) {
        for link in &mut self.links {
            if link.next.is_some() {
                link.tries = 0;
                link.next = Some(now);
            }
        }
    }

    /// Whether one of them may still be ready soon, so that the button waits
    /// for it.
    pub(super) fn waits(&self) -> bool {
        self.links.iter().any(|link| {
            let soon = link.standing.as_ref().map(Standing::may_be_ready_soon);
            !link.aims.is_empty() && soon.unwrap_or(true)
        })
    }

    /// Whether nothing more has to be asked of anybody for the present aims.
    pub(super) fn finished(&self) -> bool {
        self.links
            .iter()
            .all(|link| link.aims.is_empty() || link.finished)
    }

    /// What those that are updated together with this one said of themselves
    /// lately, by name.
    pub(super) fn theirs(&self, now: Instant) -> impl Iterator<Item = (&str, &Status)> {
        self.links
            .iter()
            .filter(|link| link.linked.together)
            .filter_map(move |link| {
                let (there, heard) = link.there.as_ref()?;
                let lately = now.duration_since(*heard) <= READY;
                lately.then_some((link.linked.device.name.as_str(), there))
            })
    }

    /// How far each is, for the person.
    pub(super) fn computers(&self) -> Vec<Computer> {
        let computer = |link: &Link| {
            let (state, says) = match &link.standing {
                _ if !link.linked.together => (computer::APART, None),
                Some(standing) => (standing.state, standing.says.clone()),
                None => (computer::UNKNOWN, None),
            };
            Computer {
                name: link.linked.device.name.clone(),
                state: state.into(),
                says,
            }
        };
        self.links.iter().map(computer).collect()
    }
}

impl Link {
    fn new(linked: Linked) -> Self {
        Self {
            linked,
            aims: Vec::new(),
            talking: None,
            there: None,
            standing: None,
            way: 0,
            missed: Vec::new(),
            away: false,
            tries: 0,
            got: (None, None),
            next: None,
            finished: false,
            reached: None,
        }
    }

    /// The device under each name it is saved under.
    fn names(&self) -> impl Iterator<Item = &Device> {
        std::iter::once(&self.linked.device).chain(&self.linked.also)
    }

    /// The device under the name it is called by. That stays the one it last
    /// answered to.
    fn called(&self) -> &Device {
        self.names().nth(self.way).unwrap_or(&self.linked.device)
    }

    fn aim(&mut self, aims: Vec<Target>, now: Instant) {
        if self.aims == aims {
            return;
        }
        // How far it was with another version says nothing about this one.
        // Without any, what came of it still holds, but nobody watches any
        // more how it goes on.
        let versions = |aims: &[Target]| -> Vec<String> {
            aims.iter().map(|aim| aim.version.clone()).collect()
        };
        if !aims.is_empty() && versions(&aims) != versions(&self.aims) {
            self.standing = None;
        }
        let stays = |it: &Standing| [computer::UPDATED, computer::OLDER].contains(&it.state);
        if aims.is_empty() && !self.finished {
            self.standing.take_if(|it| !stays(it));
        }
        self.aims = aims;
        self.missed.clear();
        self.tries = 0;
        self.finished = false;
        if self.aims.is_empty() {
            self.talking = None;
            self.next = None;
        } else if let Some(talking) = &mut self.talking {
            let turn = talking.talk.aim(self.aims.clone());
            self.go_on(turn, now);
        } else {
            self.next = Some(now);
        }
    }

    fn hear(&mut self, heard: Heard, now: Instant) {
        let Some(talking) = &mut self.talking else {
            return;
        };
        match heard {
            Heard::Answer(answer) => {
                talking.heard = Some(now);
                self.missed.clear();
                self.away = false;
                if let Some(there) = &answer.status {
                    self.there = Some((there.clone(), now));
                }
                let turn = talking.talk.hear(*answer);
                self.go_on(turn, now);
            }
            Heard::Ended(ended) => self.ended(ended, now),
        }
    }

    /// Does what the conversation asks for next.
    fn go_on(&mut self, turn: Turn, now: Instant) {
        let Some(talking) = &mut self.talking else {
            return;
        };
        if let Some(standing) = talking.talk.standing() {
            self.standing = Some(standing);
        }
        match turn {
            Turn::Ask(ask) => {
                if let Some(talking) = &mut self.talking {
                    // One that can't be asked any more says so itself.
                    let _ = talking.line.ask(&ask);
                }
            }
            Turn::Listen => {}
            Turn::Retry => {
                self.talking = None;
                self.again(now);
            }
            Turn::Later => self.finish(false, now),
            Turn::Done => self.finish(true, now),
        }
    }

    /// The conversation ended without this side's doing.
    fn ended(&mut self, ended: Ended, now: Instant) {
        let Some(talking) = self.talking.take() else {
            return;
        };
        let answered = talking.heard.is_some();
        let standing = match ended {
            // It went away in the middle, as when its service is replaced. How
            // far it was is as good as known.
            Ended::Away if answered => return self.again(now),
            Ended::Away => Standing::new(computer::ASLEEP, None),
            Ended::Older => {
                let says = "Its cagents is from before 0.2.20. Update it there once, and from \
                            then on it is updated together with this computer";
                self.standing = Some(Standing::new(computer::OLDER, Some(says.into())));
                self.finish(false, now);
                return;
            }
            Ended::Failed(why) => Standing::new(computer::CANT, Some(why)),
        };
        self.missed.push(standing);
        // Another name leads to the same computer, so it is only of use where
        // this one didn't.
        if !answered {
            let names = self.names().count();
            self.way = (self.way + 1) % names;
            if self.missed.len() < names {
                self.next = Some(now);
                return;
            }
        }
        // One that says why tells more than one that is merely away.
        let missed = std::mem::take(&mut self.missed);
        self.away = missed.iter().any(|it| it.state == computer::ASLEEP);
        self.standing = missed.into_iter().max_by_key(|it| it.says.is_some());
        self.again(now);
    }

    /// Calls again after a pause, which grows with each conversation that got
    /// no further than the one before.
    fn again(&mut self, now: Instant) {
        let there = self.there.as_ref().map(|(there, _)| there.clone());
        let got = (there, self.standing.as_ref().map(|it| it.state));
        if self.got != got {
            self.got = got;
            self.tries = 0;
        }
        self.tries += 1;
        self.next = Some(now + pause(self.tries));
    }

    /// The conversation is over for now: nothing more has to be asked of it,
    /// or, unless `done`, it can't yet.
    fn finish(&mut self, done: bool, now: Instant) {
        self.talking = None;
        self.missed.clear();
        self.away = false;
        self.finished = done;
        self.tries = 0;
        // This computer may still follow what it runs.
        let ahead = self.aims.iter().any(|aim| aim.press.is_none());
        self.next = match self.standing.as_ref().map(|it| it.state) {
            _ if done && !ahead => None,
            Some(computer::UPDATED | computer::READY) if done => Some(now + READY),
            _ => Some(now + CANT),
        };
    }

    /// Whether it wasn't there when it was last called.
    fn is_away(&self) -> bool {
        let asleep = |it: &Standing| it.state == computer::ASLEEP;
        self.away || self.standing.as_ref().is_some_and(asleep)
    }
}

#[cfg(test)]
mod tests;
