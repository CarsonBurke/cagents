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
/// A new program that crashes this soon after it was shown is a bad one, and the one before
/// it comes back.
const TO_SETTLE: Duration = Duration::from_secs(10);
/// How often in what time a crashed program is started again. One that never draws uses this
/// up as well, `TO_RETURN` each time.
const RESTARTS: usize = 2;
const RESTARTS_IN: Duration = Duration::from_secs(120);
/// A reason longer than this isn't one clause.
const MOST_LETTERS: usize = 300;

pub(crate) type Id = u32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Start {
    pub program: OsString,
    pub arguments: Vec<OsString>,
    /// The service whose program has just failed here, so that this one doesn't ask for it
    /// again.
    pub tried: Option<String>,
    /// How the program before it crashed, if that's why it's started: one clause it can tell
    /// its service.
    pub crashed: Option<String>,
}

impl Start {
    /// The same program once more after its own crash, and what it can tell of that: with a
    /// service it has tried, it would take the crash for that service's program's.
    fn again(self, crash: Option<String>) -> (Self, Option<String>) {
        let own = crash.filter(|_| self.tried.is_none());
        (self, own)
    }
}

/// How a program ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ended {
    pub status: i32,
    pub signal: Option<i32>,
    /// By itself without an error, or because someone asked it to.
    pub meant: bool,
}

impl Ended {
    fn crash(self) -> Option<String> {
        (!self.meant).then(|| match self.signal {
            Some(signal) => format!("its window crashed (signal {signal})"),
            None => format!("its window crashed (status {})", self.status),
        })
    }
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
    /// It was asked to let go, so it has to be told when that's off.
    asked: bool,
    gone: bool,
    /// The service it follows, as it calls it.
    follows: Option<String>,
    /// How the last program that was to follow it crashed.
    lost_to: Option<String>,
    /// What it let go for that one was changed, so it has to be started anew.
    anew: bool,
}

impl Side {
    /// How to start it in place of the program that should have followed it.
    fn come_back(self) -> Start {
        Start {
            tried: self.follows.or(self.again.tried),
            ..self.again
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Started; it isn't ready.
    Coming,
    /// Ready; the old one goes on until nothing is under way.
    Waiting,
    /// The old one lets go.
    Letting,
    /// The window is its own, but it isn't shown yet. After a crash it begins here. How many
    /// pictures it had drawn before that, and since when there is one to show.
    Given {
        before: Option<u32>,
        drew: Option<Instant>,
    },
    /// It wants to be shown, with a picture later than these or soon with the last it drew.
    Showing { before: u32, soon: Option<Instant> },
    /// It won't do and was killed. It may have had the window's data, so its end decides who
    /// has them now.
    Ending,
}

/// Why a program is started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    /// Someone asked for it.
    Asked,
    /// The one before crashed, and the window stands without a program.
    Crashed,
    /// The compositor went away, and every window with it.
    Lost,
}

/// A program that is to be started.
#[derive(Debug)]
struct Wish {
    start: Start,
    why: Why,
    /// What the window calls this wish. Whatever it's told about it comes with that, so that
    /// it doesn't take the end of one for the end of the next.
    ask: Option<Value>,
}

#[derive(Debug)]
struct Next {
    side: Side,
    ask: Option<Value>,
    stage: Stage,
    until: Instant,
    /// Started again after a crash, not to replace a program.
    again: bool,
    /// What it was told of that crash.
    told: Option<String>,
    /// Why it can't, in its own words.
    cant: Option<String>,
    /// It was killed for being too late, or because nobody wants it any more. How it ends
    /// says nothing about it then.
    killed: bool,
}

impl Next {
    fn crash(&self, how: Ended) -> Option<String> {
        let own = !self.killed && !self.side.closing;
        self.cant.clone().or_else(|| how.crash().filter(|_| own))
    }
}

#[derive(Debug, Default)]
pub(crate) struct Course {
    has: Option<Side>,
    next: Option<Next>,
    /// What is to be started, until it's running.
    asked: Option<Wish>,
    /// And what after that, once the program before it has ended.
    later: Option<Wish>,
    /// The last thing the old program said, for the new one.
    left: Option<Value>,
    /// The program that had the window before `next` and has ended, or before the one that
    /// has it, which until this time has yet to prove itself.
    before: Option<Start>,
    unproven: Option<Instant>,
    crashes: VecDeque<Instant>,
}

impl Course {
    pub fn begin(&mut self, start: Start) -> Vec<Do> {
        self.start(start, Why::Asked)
    }

    fn start(&mut self, start: Start, why: Why) -> Vec<Do> {
        self.wish(Wish {
            start,
            why,
            ask: None,
        })
    }

    fn wish(&mut self, wish: Wish) -> Vec<Do> {
        let start = wish.start.clone();
        self.asked = Some(wish);
        vec![Do::Start(start)]
    }

    pub fn started(&mut self, id: Id, now: Instant) -> Vec<Do> {
        let Some(Wish { start, why, ask }) = self.asked.take() else {
            return vec![Do::Kill(id)];
        };
        let told = start.crashed.clone();
        let side = Side {
            id,
            again: Start {
                crashed: None,
                ..start
            },
            closing: false,
            asked: false,
            gone: false,
            follows: None,
            lost_to: None,
            anew: false,
        };
        // A program that was told to wait for this word has nobody else to say it.
        let todo = match why {
            Why::Asked => Vec::new(),
            Why::Crashed | Why::Lost => vec![Do::Say(id, json!({ "yours": {} }))],
        };
        let again = why == Why::Crashed;
        if self.has.is_none() && !again {
            self.has = Some(side);
            return todo;
        }
        let (stage, until) = if again {
            let from_the_start = Stage::Given {
                before: Some(0),
                drew: None,
            };
            (from_the_start, now + TO_RETURN)
        } else {
            (Stage::Coming, now + TO_READY)
        };
        self.next = Some(Next {
            side,
            ask,
            stage,
            until,
            again,
            told,
            cant: None,
            killed: false,
        });
        todo
    }

    /// How to start the program that has the window once more.
    pub fn again(&self) -> Option<&Start> {
        self.has.as_ref().map(|side| &side.again)
    }

    /// What was to be started can't be.
    pub fn not_started(&mut self) -> Vec<Do> {
        match self.asked.take() {
            Some(wish) if self.has.is_some() => self.keep_the_old(wish.ask, None),
            // Without a keeper it may do.
            Some(wish) => vec![Do::StepAside(wish.start)],
            None => Vec::new(),
        }
    }

    pub fn said(&mut self, id: Id, word: &Map<String, Value>, now: Instant) -> Vec<Do> {
        let is = |name: &str| {
            word.get(name)
                .is_some_and(|value| *value == Value::Bool(true))
        };
        if let Some(side) = self.side(id) {
            if let Some(window) = word.get("window") {
                if let Some(arguments) = arguments_again(window) {
                    side.again.arguments = arguments;
                }
                if let Some(follows) = window.get("follows") {
                    side.follows = Some(clause(follows));
                }
            }
            side.closing |= is("closing");
        }
        let mut todo = Vec::new();
        if let Some(side) = self.has.as_mut().filter(|side| side.id == id) {
            side.anew |= is("again");
            if is("closing") || is("withdraw") {
                self.later = None;
                todo.extend(self.stop_next(now));
            }
            if let Some(start) = word.get("replace").and_then(start_of)
                && self.asked.is_none()
            {
                let wish = Wish {
                    start,
                    why: Why::Asked,
                    ask: word.get("ask").cloned(),
                };
                match self.stage() {
                    None => {}
                    Some(Stage::Coming | Stage::Waiting) => todo.extend(self.drop_next()),
                    // It hasn't let go, and the one that was to have the window ends first.
                    Some(Stage::Letting | Stage::Ending) => {
                        self.later = Some(wish);
                        todo.extend(self.stop_next(now));
                        return todo;
                    }
                    // It's too late to change that.
                    Some(Stage::Given { .. } | Stage::Showing { .. }) => return todo,
                }
                todo.extend(self.wish(wish));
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
            if !next.killed {
                next.cant = Some(clause(why));
            }
            let (ask, cant) = (next.ask.clone(), next.cant.clone());
            todo.extend(self.stop_next(now));
            if self.next.is_none() {
                todo.extend(self.keep_the_old(ask, cant));
            }
        } else if is("ready") && next.stage == Stage::Coming {
            next.stage = Stage::Waiting;
            next.until = now + TO_QUIET;
        } else if is("show")
            && let Stage::Given { before, .. } = next.stage
        {
            next.stage = Stage::Showing {
                before: before.unwrap_or(0),
                soon: Some(now + LAST_PICTURE),
            };
        }
        todo
    }

    pub fn ended(&mut self, id: Id, how: Ended, sight: &impl Sight, now: Instant) -> Vec<Do> {
        if self.has.as_ref().is_some_and(|side| side.id == id) {
            let mut side = self.has.take().expect("just seen");
            // It was its wish; the one that comes instead has its own.
            self.later = None;
            if side.closing || how.meant && !side.gone && !side.anew {
                let mut todo = self.drop_next();
                todo.push(Do::End(how.status));
                return todo;
            }
            return match self.next.as_ref().map(|next| next.stage) {
                None if side.anew => {
                    // It has come back from any later one, so none before it counts.
                    self.before = None;
                    let crashed = side.lost_to.take();
                    self.start_again(side.come_back(), how, crashed, sight, now)
                }
                None => {
                    let unproven = self.unproven.take().is_some_and(|until| now < until);
                    let (start, crashed) = match self.before.take().filter(|_| unproven) {
                        Some(before) => (before, how.crash()),
                        None => side.again.again(how.crash()),
                    };
                    self.start_again(start, how, crashed, sight, now)
                }
                Some(stage) => {
                    self.before = Some(side.come_back());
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
        let crashed = next.crash(how);
        match &self.has {
            Some(_) => self.keep_the_old(next.ask, crashed),
            None if next.again
                && (next.side.closing || how.meant && next.stage != Stage::Ending) =>
            {
                vec![Do::End(how.status)]
            }
            None => {
                let (start, crashed) = match self.before.take() {
                    Some(before) => (before, crashed),
                    None => next.side.again.again(crashed),
                };
                // One that was only too slow has told nobody of the crash before it.
                self.start_again(start, how, crashed.or(next.told), sight, now)
            }
        }
    }

    /// The compositor has ended the connection, and every window with it.
    pub fn lost(&mut self, now: Instant) -> Vec<Do> {
        (self.unproven, self.later) = (None, None);
        let (has, next) = (self.has.take(), self.next.take());
        let mut todo: Vec<Do> = Vec::new();
        let sides = has.iter().chain(next.as_ref().map(|next| &next.side));
        todo.extend(sides.map(|side| Do::Kill(side.id)));
        let start = match (has, next, self.before.take()) {
            (Some(has), ..) if has.closing => {
                todo.push(Do::End(0));
                return todo;
            }
            (None, Some(next), _) if next.again && next.side.closing => {
                todo.push(Do::End(0));
                return todo;
            }
            (Some(has), ..) => has.again,
            (None, _, Some(before)) => before,
            (None, Some(next), None) => next.side.again,
            (None, None, None) => return todo,
        };
        if self.may_start_again(now) {
            todo.extend(self.start(start, Why::Lost));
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
        let (late, again) = (now >= next.until, next.again);
        if let Stage::Given { before, .. } = &mut next.stage {
            before.get_or_insert_with(|| sight.pictures(id));
        }
        match next.stage {
            Stage::Waiting if sight.quiet() || late || self.has.is_none() => {
                let Some(old) = &mut self.has else {
                    return self.give(now);
                };
                old.asked = true;
                next.stage = Stage::Letting;
                next.until = now + TO_GONE;
                vec![Do::Hold, Do::Say(old.id, about("let_go", next.ask.clone()))]
            }
            Stage::Waiting => Vec::new(),
            Stage::Letting if late => {
                next.until = now + TO_GONE;
                self.has.iter().map(|old| Do::Kill(old.id)).collect()
            }
            Stage::Given { before, drew: None } if sight.pictures(id) > 0 => {
                let drew = Some(now);
                next.stage = Stage::Given { before, drew };
                Vec::new()
            }
            Stage::Given {
                drew: Some(drew), ..
            } if again && now >= drew + UNASKED => self.show(now),
            Stage::Showing { before, soon } => {
                let pictures = sight.pictures(id);
                let waited = soon.is_none_or(|soon| now >= soon);
                if pictures > before || waited && pictures > 0 {
                    return self.show(now);
                }
                if late {
                    return self.too_late(id);
                }
                let soon = soon.filter(|_| !waited);
                next.stage = Stage::Showing { before, soon };
                Vec::new()
            }
            Stage::Coming | Stage::Given { .. } if late => self.too_late(id),
            Stage::Ending if late => {
                next.until = now + TO_GONE;
                vec![Do::Kill(id)]
            }
            Stage::Coming | Stage::Letting | Stage::Given { .. } | Stage::Ending => Vec::new(),
        }
    }

    pub fn next_turn(&self) -> Option<Instant> {
        let next = self.next.as_ref()?;
        Some(match next.stage {
            Stage::Given {
                drew: Some(drew), ..
            } if next.again => next.until.min(drew + UNASKED),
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
        next.stage = Stage::Given {
            before: None,
            drew: None,
        };
        next.until = now + TO_SHOW;
        let left = self.left.take().unwrap_or_else(|| json!({}));
        vec![Do::Pass(next.side.id, json!({ "yours": left }))]
    }

    fn show(&mut self, now: Instant) -> Vec<Do> {
        let Some(next) = self.next.take() else {
            return Vec::new();
        };
        let mut todo = vec![Do::Show(next.side.id)];
        // Two seconds are enough to end; what mattered was written before `gone`.
        if let Some(old) = self.has.take() {
            todo.push(Do::Say(old.id, json!({ "end": true })));
            self.before = Some(old.come_back());
        }
        self.unproven = (!next.again).then(|| now + TO_SETTLE);
        self.has = Some(next.side);
        todo
    }

    fn too_late(&mut self, id: Id) -> Vec<Do> {
        // Its end is what decides; see `ended`.
        if let Some(next) = &mut self.next {
            next.until += TO_READY;
            next.killed = true;
        }
        vec![Do::Kill(id)]
    }

    /// The next one won't do. If it can't have the window's data yet, that's all; otherwise
    /// what follows waits for its end, see `ended`.
    fn stop_next(&mut self, now: Instant) -> Vec<Do> {
        if self.has.as_ref().is_some_and(|old| !old.asked) {
            return self.drop_next();
        }
        let next = self.next.as_mut();
        let Some(next) = next.filter(|next| next.stage != Stage::Ending) else {
            return Vec::new();
        };
        next.stage = Stage::Ending;
        next.until = now + TO_GONE;
        next.killed = true;
        vec![Do::Kill(next.side.id)]
    }

    fn drop_next(&mut self) -> Vec<Do> {
        self.asked = None;
        let next = self.next.take();
        next.iter().map(|next| Do::Kill(next.side.id)).collect()
    }

    /// The program that has the window hears that nothing came of what it asked for, and goes
    /// on if it was to let go. If the new program crashed, it hears that too. Then it gets
    /// what it has asked for since.
    fn keep_the_old(&mut self, ask: Option<Value>, crashed: Option<String>) -> Vec<Do> {
        self.left = None;
        let Some(old) = &mut self.has else {
            return Vec::new();
        };
        let mut stay = about("stay", ask);
        if let Some(crashed) = &crashed {
            stay["crashed"] = crashed.as_str().into();
        }
        old.lost_to = crashed;
        let mut todo = vec![Do::Say(old.id, stay)];
        if old.asked {
            todo.push(Do::LetThrough);
        }
        (old.asked, old.gone) = (false, false);
        if let Some(wish) = self.later.take() {
            todo.extend(self.wish(wish));
        }
        todo
    }

    fn start_again(
        &mut self,
        start: Start,
        how: Ended,
        crashed: Option<String>,
        sight: &impl Sight,
        now: Instant,
    ) -> Vec<Do> {
        if !sight.stands() || !self.may_start_again(now) {
            return vec![Do::End(how.status)];
        }
        self.start(Start { crashed, ..start }, Why::Crashed)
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

/// A word about something the window has asked for, by the name it gave that.
fn about(name: &str, ask: Option<Value>) -> Value {
    let mut word = json!({ name: true });
    if let Some(ask) = ask {
        word["ask"] = ask;
    }
    word
}

/// What a program said, fit for the environment of the next one.
fn clause(said: &Value) -> String {
    let text = match said {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let plain = |letter: char| if letter.is_control() { ' ' } else { letter };
    text.chars().take(MOST_LETTERS).map(plain).collect()
}

fn start_of(word: &Value) -> Option<Start> {
    Some(Start {
        program: word.get("program")?.as_str()?.into(),
        arguments: strings(word.get("arguments")).unwrap_or_default(),
        tried: None,
        crashed: None,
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
