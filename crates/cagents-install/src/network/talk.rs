//! One conversation with a linked computer, apart from the connection that
//! carries it.

use super::{
    Answer, Ask, GO, HELLO, PREPARE, Refused, Status, Step, WATCH, computer, reaches, stands,
};
use crate::Target;

/// What comes next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Turn {
    Ask(Ask),
    /// The other computer goes on by itself, and says how.
    Listen,
    /// There is nothing more to say. `again` asks for another conversation
    /// after a while.
    Over {
        again: bool,
    },
}

/// How far the other computer is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Standing {
    /// One of the words in [`computer`].
    pub state: &'static str,
    /// What a person should know about it, in one sentence.
    pub says: Option<String>,
}

impl Standing {
    pub fn new(state: &'static str, says: Option<String>) -> Self {
        Self { state, says }
    }

    /// Whether it may still be ready soon, so that it is worth waiting for.
    /// One that says why it isn't doesn't hold up the others.
    pub fn may_be_ready_soon(&self) -> bool {
        self.state == computer::PREPARING && self.says.is_none()
    }
}

pub struct Talk {
    /// The name of this computer.
    by: String,
    aims: Vec<Target>,
    /// What it was told. To say the same again would change nothing.
    told: Vec<Ask>,
    /// It has yet to answer the last of these. What it says of itself until
    /// then is from before.
    waiting: bool,
    there: Option<Status>,
    /// Why it doesn't do what it was told, or can't be told anything.
    refused: Option<Standing>,
}

impl Talk {
    /// Tells the other computer what `aims` ask of it, in that order.
    pub fn new(by: &str, aims: Vec<Target>) -> Self {
        Self {
            by: by.to_owned(),
            aims,
            told: Vec::new(),
            waiting: false,
            there: None,
            refused: None,
        }
    }

    /// The first question.
    pub fn begin(&self) -> Ask {
        Ask::new(HELLO)
    }

    /// What it last said of itself.
    pub fn there(&self) -> Option<&Status> {
        self.there.as_ref()
    }

    /// Goes on with other aims than before.
    pub fn aim(&mut self, aims: Vec<Target>) -> Turn {
        self.aims = aims;
        self.turn()
    }

    pub fn hear(&mut self, answer: Answer) -> Turn {
        if let Some(status) = answer.status {
            self.there = Some(status);
            return self.turn();
        }
        self.waiting = false;
        if let Some(Refused { why, retry, reason }) = answer.refused {
            let state = match reason.as_deref() {
                Some(Refused::FAILED) => computer::WENT_BACK,
                _ if retry => computer::PREPARING,
                _ => computer::CANT,
            };
            self.refused = Some(Standing::new(state, Some(why)));
            return Turn::Over { again: retry };
        }
        if answer.unsupported.is_some() {
            self.refused = Some(Standing::new(computer::OLDER, None));
            return Turn::Over { again: false };
        }
        Turn::Ask(Ask::new(WATCH))
    }

    fn turn(&mut self) -> Turn {
        let Some(there) = self.there.as_ref().filter(|_| !self.waiting) else {
            return Turn::Listen;
        };
        for target in &self.aims {
            let word = match stands(there, target).0 {
                Step::Done => continue,
                Step::Wait => return Turn::Listen,
                Step::Prepare => PREPARE,
                Step::Go => GO,
            };
            let mut ask = Ask {
                version: Some(target.version.clone()),
                ..Ask::new(word)
            };
            if word == GO {
                ask.press.clone_from(&target.press);
                ask.by = Some(self.by.clone());
            }
            if self.told.contains(&ask) {
                return Turn::Over { again: true };
            }
            self.told.push(ask.clone());
            self.waiting = true;
            return Turn::Ask(ask);
        }
        Turn::Over { again: false }
    }

    /// How far it is with the first aim it hasn't reached. Nothing before it
    /// said anything. `running` is what this computer runs, for one that has
    /// nothing to do.
    pub fn standing(&self, running: &str) -> Option<Standing> {
        if let Some(refused) = &self.refused {
            return Some(refused.clone());
        }
        let there = self.there.as_ref()?;
        let mut standing = None;
        for target in &self.aims {
            let (step, state, says) = stands(there, target);
            standing = Some(Standing::new(state, says));
            if step != Step::Done {
                break;
            }
        }
        standing.or_else(|| {
            let has = |it: &Option<String>| it.as_deref().is_some_and(|it| reaches(it, running));
            (has(&there.running) || there.running.is_none() && has(&there.selected))
                .then(|| Standing::new(computer::UPDATED, None))
        })
    }
}
