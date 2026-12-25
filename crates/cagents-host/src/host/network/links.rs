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
/// which this computer then follows.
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
    /// What it last said of itself.
    there: Option<Status>,
    standing: Option<Standing>,
    /// How many conversations in a row led to nothing.
    tries: usize,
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
                if late {
                    link.ended(Ended::Away, now);
                }
                continue;
            }
            let Some(next) = link.next else {
                continue;
            };
            let reached = reached(&link.linked.device);
            let is_back = reached > link.reached && link.is_away();
            link.reached = reached.max(link.reached);
            if next > now && !is_back {
                continue;
            }
            self.last += 1;
            let talk = Talk::new(&self.by, link.aims.clone());
            match (self.dial)(self.last, &link.linked.device) {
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
                    link.again(now, now);
                }
            }
        }
    }

    /// Calls everybody at once who still has something to do, as after this
    /// computer slept or joined another network.
    pub(super) fn wake(&mut self, now: Instant) {
        for link in &mut self.links {
            if link.talking.take().is_some() || link.next.is_some() {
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

    /// What those that are updated together with this one last said, by name.
    pub(super) fn theirs(&self) -> impl Iterator<Item = (&str, &Status)> {
        self.links
            .iter()
            .filter(|link| link.linked.together)
            .filter_map(|link| Some((link.linked.device.name.as_str(), link.there.as_ref()?)))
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
            tries: 0,
            next: None,
            finished: false,
            reached: None,
        }
    }

    fn aim(&mut self, aims: Vec<Target>, now: Instant) {
        if self.aims == aims {
            return;
        }
        // How far it was with another version says nothing about this one.
        // Without any, what it reached still holds.
        let versions = |aims: &[Target]| -> Vec<String> {
            aims.iter().map(|aim| aim.version.clone()).collect()
        };
        if !aims.is_empty() && versions(&aims) != versions(&self.aims) {
            self.standing = None;
        }
        self.aims = aims;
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
        if let Some(there) = talking.talk.there() {
            self.there = Some(there.clone());
        }
        if let Some(standing) = talking.talk.standing() {
            self.standing = Some(self.tell(standing));
        }
        match turn {
            Turn::Ask(ask) => {
                if let Some(talking) = &mut self.talking {
                    // One that can't be asked any more says so itself.
                    let _ = talking.line.ask(&ask);
                }
            }
            Turn::Listen => {}
            Turn::Over { again } => {
                let begun = self.talking.take().map_or(now, |talking| talking.begun);
                if again {
                    self.again(begun, now);
                } else {
                    self.finish(now);
                }
            }
        }
    }

    /// The conversation ended without this side's doing.
    fn ended(&mut self, ended: Ended, now: Instant) {
        let Some(talking) = self.talking.take() else {
            return;
        };
        match ended {
            // It went away in the middle, as when its service is replaced. How
            // far it was is as good as known.
            Ended::Away if talking.heard.is_some() => {}
            Ended::Away => self.standing = Some(Standing::new(computer::ASLEEP, None)),
            Ended::Older => {
                let says = "Its cagents is from before 0.2.20. Update it there once, and from \
                            then on it is updated together with this computer";
                self.standing = Some(Standing::new(computer::OLDER, Some(says.into())));
                self.finish(now);
                return;
            }
            Ended::Failed(why) => {
                self.standing = Some(Standing::new(computer::CANT, Some(why)));
            }
        }
        self.again(talking.begun, now);
    }

    /// Calls again after a pause, which grows with each conversation that was
    /// no longer than it.
    fn again(&mut self, begun: Instant, now: Instant) {
        if now.duration_since(begun) > pause(self.tries) {
            self.tries = 0;
        }
        self.tries += 1;
        self.next = Some(now + pause(self.tries));
    }

    /// There is nothing more to ask of it for now.
    fn finish(&mut self, now: Instant) {
        self.finished = true;
        self.tries = 0;
        self.next = match self.standing.as_ref().map(|it| it.state) {
            Some(computer::UPDATED) => None,
            Some(computer::READY) => Some(now + READY),
            _ => Some(now + CANT),
        };
    }

    /// Whether it wasn't there when it was last called.
    fn is_away(&self) -> bool {
        self.standing
            .as_ref()
            .is_some_and(|it| it.state == computer::ASLEEP)
    }

    /// A whole sentence about a version that didn't work there.
    fn tell(&self, standing: Standing) -> Standing {
        let running = self.there.as_ref().and_then(|it| it.running.as_ref());
        let (computer::WENT_BACK, Some(running), Some(aim)) =
            (standing.state, running, self.aims.first())
        else {
            return standing;
        };
        let reason = standing.says.unwrap_or_default();
        let says = format!(
            "cagents {} didn't work there, so {running} is back. {reason}",
            aim.version
        );
        Standing::new(standing.state, Some(says.trim_end().to_owned()))
    }
}

#[cfg(test)]
mod tests;
