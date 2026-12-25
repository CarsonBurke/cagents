//! Which program has the window and what happens next: only the decisions, as an answer to
//! what programs say, when they end and how late it is.

use std::{
    collections::VecDeque,
    ffi::OsString,
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};

/// A new program has this long until it could take the window.
const TO_READY: Duration = Duration::from_secs(15);
/// The window's program goes on this long for the sake of a drag or a half-typed word.
const TO_QUIET: Duration = Duration::from_secs(1);
/// And has this long to let go, after which it's ended. That must lose nothing.
const TO_GONE: Duration = Duration::from_secs(2);
/// The new one then has this long until it can be seen.
const TO_SHOW: Duration = Duration::from_secs(5);
/// A program started again after a crash does all of that in one go.
const TO_RETURN: Duration = Duration::from_secs(30);
/// One that doesn't know that it has to say `show` is shown this long after it drew.
const UNASKED: Duration = Duration::from_millis(1500);
/// The picture that belongs to `show` may still be on its way.
const LAST_PICTURE: Duration = Duration::from_millis(34);
/// How often in what time a crashed program is started again.
const RESTARTS: usize = 2;
const RESTARTS_IN: Duration = Duration::from_secs(60);

pub(crate) type Id = u32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Start {
    pub program: OsString,
    pub arguments: Vec<OsString>,
}

/// How a program ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ended {
    pub status: i32,
    /// By itself without an error, or because someone asked it to.
    pub meant: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Do {
    /// Starts a program; `started` tells its number.
    Start(Start),
    Say(Id, Value),
    /// Says it with the descriptors that came with `gone`.
    Pass(Id, Value),
    Kill(Id),
    /// Keys and presses wait from now on.
    Hold,
    /// They go to the program that has the window.
    LetThrough,
    Show(Id),
    /// The keeper ends as its program did.
    End(i32),
    /// The program goes on by itself, without a keeper.
    StepAside(Start),
}

/// What only the compositor's side knows.
pub(crate) trait Sight {
    /// Nothing is under way that the next program couldn't take up.
    fn quiet(&self) -> bool;
    /// How many pictures a hidden program has drawn.
    fn pictures(&self, id: Id) -> u32;
    /// Whether there is a window with a picture.
    fn stands(&self) -> bool;
}

#[derive(Debug)]
struct Side {
    id: Id,
    /// How to start it again.
    again: Start,
    closing: bool,
    gone: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Started; it isn't ready.
    Coming,
    /// Ready; the old one goes on until nothing is under way.
    Waiting,
    /// The old one lets go.
    Letting,
    /// The window is its own, but it isn't shown yet. After a crash it begins here.
    Given { drew: Option<Instant> },
    /// It wants to be shown, with a picture later than these or soon with the last it drew.
    Showing { after: u32, soon: Option<Instant> },
}

#[derive(Debug)]
struct Next {
    side: Side,
    stage: Stage,
    until: Instant,
    /// Started again after a crash, not to replace a program.
    again: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Course {
    has: Option<Side>,
    next: Option<Next>,
    /// What was asked to be started and how, until it's running.
    asked: Option<(Start, bool)>,
    /// The last thing the old program said, for the new one.
    left: Option<Value>,
    /// The program that had the window before `next` and has ended.
    before: Option<Start>,
    crashes: VecDeque<Instant>,
}

impl Course {
    pub fn begin(&mut self, start: Start) -> Vec<Do> {
        self.asked = Some((start.clone(), false));
        vec![Do::Start(start)]
    }

    pub fn started(&mut self, id: Id, now: Instant) -> Vec<Do> {
        let Some((start, again)) = self.asked.take() else {
            return vec![Do::Kill(id)];
        };
        let side = Side {
            id,
            again: start,
            closing: false,
            gone: false,
        };
        if self.has.is_none() && !again {
            self.has = Some(side);
            return Vec::new();
        }
        let (stage, until) = if again {
            (Stage::Given { drew: None }, now + TO_RETURN)
        } else {
            (Stage::Coming, now + TO_READY)
        };
        self.next = Some(Next {
            side,
            stage,
            until,
            again,
        });
        if again {
            vec![Do::Say(id, json!({ "yours": {} }))]
        } else {
            Vec::new()
        }
    }

    /// How to start the program that has the window once more.
    pub fn again(&self) -> Option<&Start> {
        self.has.as_ref().map(|side| &side.again)
    }

    /// What was to be started can't be.
    pub fn not_started(&mut self, why: &str) -> Vec<Do> {
        match self.asked.take() {
            Some(_) if self.has.is_some() => self.keep_the_old(why),
            // Without a keeper it may do.
            Some((start, _)) => vec![Do::StepAside(start)],
            None => Vec::new(),
        }
    }

    pub fn said(&mut self, id: Id, word: &Map<String, Value>, now: Instant) -> Vec<Do> {
        let is = |name: &str| {
            word.get(name)
                .is_some_and(|value| *value == Value::Bool(true))
        };
        if let Some(side) = self.side(id) {
            if let Some(arguments) = word.get("window").and_then(|w| arguments_again(w)) {
                side.again.arguments = arguments;
            }
            side.closing |= is("closing");
        }
        let mut todo = Vec::new();
        if self.has.as_ref().is_some_and(|side| side.id == id) {
            if is("closing") || is("withdraw") {
                todo.extend(self.give_up_next(None));
            }
            if let Some(start) = word.get("replace").and_then(start_of)
                && self.asked.is_none()
            {
                match self.next.as_ref().map(|next| next.stage) {
                    None => {}
                    Some(Stage::Coming | Stage::Waiting) => todo.extend(self.give_up_next(None)),
                    // It's too late to change that.
                    Some(_) => return todo,
                }
                self.asked = Some((start.clone(), false));
                todo.push(Do::Start(start));
            }
            if let Some(gone) = word.get("gone")
                && self.stage() == Some(Stage::Letting)
            {
                self.has.as_mut().expect("just seen").gone = true;
                self.left = Some(gone.clone());
                todo.extend(self.give(now));
            }
            return todo;
        }
        let Some(next) = self.next.as_mut().filter(|next| next.side.id == id) else {
            return todo;
        };
        if let Some(why) = word.get("cant") {
            todo.extend(self.give_up_next(Some(why.as_str().unwrap_or("it can't"))));
        } else if is("ready") && next.stage == Stage::Coming {
            next.stage = Stage::Waiting;
            next.until = now + TO_QUIET;
        } else if is("show") && matches!(next.stage, Stage::Given { .. }) {
            next.stage = Stage::Showing {
                after: u32::MAX,
                soon: Some(now + LAST_PICTURE),
            };
        }
        todo
    }

    pub fn ended(&mut self, id: Id, how: Ended, sight: &impl Sight, now: Instant) -> Vec<Do> {
        if self.has.as_ref().is_some_and(|side| side.id == id) {
            let side = self.has.take().expect("just seen");
            if side.closing || how.meant && !side.gone {
                let mut todo = self.give_up_next(None);
                todo.push(Do::End(how.status));
                return todo;
            }
            return match self.next.as_ref().map(|next| next.stage) {
                None => self.start_again(side.again, how, sight, now),
                Some(stage) => {
                    self.before = Some(side.again);
                    // Otherwise the next one gets the window once it's ready.
                    if stage == Stage::Letting {
                        self.give(now)
                    } else {
                        Vec::new()
                    }
                }
            };
        }
        let Some(next) = self.next.take_if(|next| next.side.id == id) else {
            return Vec::new();
        };
        match &self.has {
            Some(_) => self.keep_the_old("the new program ended"),
            None if next.again && (how.meant || next.side.closing) => vec![Do::End(how.status)],
            None => {
                let start = self.before.take().unwrap_or(next.side.again);
                self.start_again(start, how, sight, now)
            }
        }
    }

    /// The compositor has ended the connection, and every window with it.
    pub fn lost(&mut self, now: Instant) -> Vec<Do> {
        let sides = [self.has.take(), self.next.take().map(|next| next.side)];
        let mut todo: Vec<Do> = Vec::new();
        todo.extend(sides.iter().flatten().map(|side| Do::Kill(side.id)));
        let start = match (sides, self.before.take()) {
            ([Some(has), _], _) => has.again,
            (_, Some(before)) => before,
            ([None, Some(next)], None) => next.again,
            ([None, None], None) => return todo,
        };
        if self.may_start_again(now) {
            self.asked = Some((start.clone(), false));
            todo.push(Do::Start(start));
        } else {
            // What the compositor refuses may be the keeper's doing.
            todo.push(Do::StepAside(start));
        }
        todo
    }

    /// Has to be called at `next_turn` at the latest, and after each picture.
    pub fn turn(&mut self, sight: &impl Sight, now: Instant) -> Vec<Do> {
        let Some(next) = self.next.as_mut() else {
            return Vec::new();
        };
        let id = next.side.id;
        let late = now >= next.until;
        match next.stage {
            Stage::Waiting if sight.quiet() || late || self.has.is_none() => {
                let Some(old) = &self.has else {
                    return self.give(now);
                };
                next.stage = Stage::Letting;
                next.until = now + TO_GONE;
                vec![Do::Hold, Do::Say(old.id, json!({ "let_go": true }))]
            }
            Stage::Waiting => Vec::new(),
            Stage::Letting if late => {
                next.until = now + TO_GONE;
                self.has.iter().map(|old| Do::Kill(old.id)).collect()
            }
            Stage::Given { drew: None } if sight.pictures(id) > 0 => {
                next.stage = Stage::Given { drew: Some(now) };
                Vec::new()
            }
            Stage::Given { drew: Some(drew) } if now >= drew + UNASKED => self.show(),
            Stage::Showing { after, soon } => {
                let pictures = sight.pictures(id);
                let waited = soon.is_none_or(|soon| now >= soon);
                if pictures > 0 && (pictures > after || waited) {
                    return self.show();
                }
                if late {
                    return self.too_late(id);
                }
                next.stage = Stage::Showing {
                    after: after.min(pictures),
                    soon: soon.filter(|_| !waited),
                };
                Vec::new()
            }
            Stage::Coming | Stage::Given { .. } if late => self.too_late(id),
            Stage::Coming | Stage::Letting | Stage::Given { .. } => Vec::new(),
        }
    }

    pub fn next_turn(&self) -> Option<Instant> {
        let next = self.next.as_ref()?;
        Some(match next.stage {
            Stage::Given { drew: Some(drew) } => next.until.min(drew + UNASKED),
            Stage::Showing { soon, .. } => soon.map_or(next.until, |soon| next.until.min(soon)),
            _ => next.until,
        })
    }

    // ----

    fn side(&mut self, id: Id) -> Option<&mut Side> {
        let next = self.next.as_mut().map(|next| &mut next.side);
        self.has.iter_mut().chain(next).find(|side| side.id == id)
    }

    fn stage(&self) -> Option<Stage> {
        self.next.as_ref().map(|next| next.stage)
    }

    /// Nobody else has the window's data any more.
    fn give(&mut self, now: Instant) -> Vec<Do> {
        let Some(next) = &mut self.next else {
            return Vec::new();
        };
        next.stage = Stage::Given { drew: None };
        next.until = now + TO_SHOW;
        let left = self.left.take().unwrap_or_else(|| json!({}));
        vec![Do::Pass(next.side.id, json!({ "yours": left }))]
    }

    fn show(&mut self) -> Vec<Do> {
        let Some(next) = self.next.take() else {
            return Vec::new();
        };
        let mut todo = vec![Do::Show(next.side.id)];
        // Two seconds are enough to end; what mattered was written before `gone`.
        todo.extend(
            self.has
                .take()
                .map(|old| Do::Say(old.id, json!({ "end": true }))),
        );
        if !next.again {
            // It works: what crashed earlier says nothing about this one.
            self.crashes.clear();
        }
        self.before = None;
        self.has = Some(next.side);
        todo
    }

    fn too_late(&mut self, id: Id) -> Vec<Do> {
        // Its end is what decides; see `ended`.
        if let Some(next) = &mut self.next {
            next.until += TO_READY;
        }
        vec![Do::Kill(id)]
    }

    fn give_up_next(&mut self, why: Option<&str>) -> Vec<Do> {
        self.asked = None;
        let Some(next) = self.next.take() else {
            return Vec::new();
        };
        let mut todo = vec![Do::Kill(next.side.id)];
        if let Some(why) = why {
            todo.extend(self.keep_the_old(why));
        } else if matches!(
            next.stage,
            Stage::Letting | Stage::Given { .. } | Stage::Showing { .. }
        ) {
            todo.extend(self.keep_the_old("withdrawn"));
        }
        todo
    }

    fn keep_the_old(&mut self, why: &str) -> Vec<Do> {
        self.left = None;
        let Some(old) = &mut self.has else {
            return Vec::new();
        };
        old.gone = false;
        vec![
            Do::Say(old.id, json!({ "stay": { "why": why } })),
            Do::LetThrough,
        ]
    }

    fn start_again(
        &mut self,
        start: Start,
        how: Ended,
        sight: &impl Sight,
        now: Instant,
    ) -> Vec<Do> {
        if !sight.stands() || !self.may_start_again(now) {
            return vec![Do::End(how.status)];
        }
        self.asked = Some((start.clone(), true));
        vec![Do::Start(start)]
    }

    fn may_start_again(&mut self, now: Instant) -> bool {
        while self
            .crashes
            .front()
            .is_some_and(|crash| now >= *crash + RESTARTS_IN)
        {
            self.crashes.pop_front();
        }
        self.crashes.push_back(now);
        self.crashes.len() <= RESTARTS
    }
}

fn start_of(word: &Value) -> Option<Start> {
    Some(Start {
        program: word.get("program")?.as_str()?.into(),
        arguments: strings(word.get("arguments")).unwrap_or_default(),
    })
}

/// How a window wants to be started again: with these arguments, or else for its slot.
fn arguments_again(window: &Value) -> Option<Vec<OsString>> {
    strings(window.get("arguments")).or_else(|| {
        let slot = window.get("slot")?.as_str()?;
        Some(vec!["--window".into(), slot.into()])
    })
}

fn strings(value: Option<&Value>) -> Option<Vec<OsString>> {
    let list = value?.as_array()?;
    Some(
        list.iter()
            .filter_map(|text| text.as_str().map(OsString::from))
            .collect(),
    )
}

#[cfg(test)]
mod tests;
