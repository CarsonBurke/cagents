//! One conversation with a linked computer, apart from the connection that
//! carries it.

use super::{
    Answer, Ask, GO, HELLO, PREPARE, Refused, Status, Step, WATCH, computer, plan::isnt_used,
    stands,
};
use crate::{Target, state::now};

/// What comes next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Turn {
    Ask(Ask),
    /// The other computer goes on by itself, and says how.
    Listen,
    /// It is over, and another one soon may lead further.
    Retry,
    /// The same, but somebody there has to do something first, so that one is
    /// only worth it after a long while.
    Later,
    /// There is nothing more to say.
    Done,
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
    /// What it was told, whenever that was. To say the same again would change
    /// nothing.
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
        if answer.unsupported.is_some() {
            self.refused = Some(Standing::new(computer::OLDER, None));
            return Turn::Later;
        }
        let refused = answer.refused;
        // What came of a press that is over there, it says of itself.
        let refused = refused.filter(|it| it.reason.as_deref() != Some(Refused::OVER));
        let Some(Refused { why, retry, reason }) = refused else {
            return Turn::Ask(Ask::new(WATCH));
        };
        let version = self.told.last().and_then(|ask| ask.version.as_deref());
        let (turn, state, says) = match (reason.as_deref(), version) {
            (Some(Refused::FAILED), Some(version)) => {
                (Turn::Done, computer::WENT_BACK, isnt_used(version, &why))
            }
            _ if retry => (Turn::Retry, computer::PREPARING, why),
            _ => (Turn::Later, computer::CANT, why),
        };
        self.refused = Some(Standing::new(state, Some(says)));
        turn
    }

    fn turn(&mut self) -> Turn {
        let Some(there) = self.there.as_ref().filter(|_| !self.waiting) else {
            return Turn::Listen;
        };
        let mut over = Turn::Done;
        for target in &self.aims {
            let word = match stands(there, target).0 {
                Step::Done => continue,
                Step::Later => {
                    over = Turn::Later;
                    continue;
                }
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
                return Turn::Retry;
            }
            self.told.push(ask.clone());
            self.waiting = true;
            if word == GO {
                ask.ago = Some(now().as_secs().saturating_sub(target.at));
            }
            return Turn::Ask(ask);
        }
        over
    }

    /// How far it is with the first aim it hasn't reached. Nothing before it
    /// said anything.
    pub fn standing(&self) -> Option<Standing> {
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
        standing
    }
}
