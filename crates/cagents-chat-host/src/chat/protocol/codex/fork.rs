//! What a new fork is told before it opens.
//!
//! Codex can give a fork the account's own mode instead of the one the chat
//! has, or more than that mode's name gives. So the mode is set there before the
//! fork is opened anywhere. Codex 0.160.0 and 0.177.1 copy no goal. One that did
//! would begin turns for it at once, so where the chat has a goal under way, the
//! fork's is paused before the mode is set. A turn begun before the pause arrives
//! would run in the mode Codex gave the fork.
//!
//! A chat that was in full access lacks what the person's own permission
//! profile denies until that is put back, and so does its fork, whose own
//! process puts it back.
//!
//! The fork opens without what Codex hasn't answered for within [`FORK_WAIT`].
//! What it still lacks then is told with it ([`ForkMade`]), for its own process
//! to put right.
//!
//! It opens on a server of its own, which Codex refuses while this chat's has
//! the fork loaded. No request unloads just that, and one that nobody
//! subscribes to stays loaded for a while. Archiving a thread does unload it,
//! so the fork is archived and brought back ([`Frees`]). `ForkMade` tells of
//! that before, or a fork whose chat ends in between would stay archived. What
//! Codex refuses or doesn't answer within another [`FORK_WAIT`] is told as an
//! error, and the fork opens as far as it can.
use super::{Codex, Event, MODE_REPORT_WAIT, Pending, Step, Value, goal, json, left_to_do};
use super::{
    mode_switch::{allows_more, gives_full_access},
    permission_settings, string,
};
use crate::chat::ForkMade;
use std::time::{Duration, Instant};

const FORK_WAIT: Duration = MODE_REPORT_WAIT;

/// What frees a fork for another server, in this order.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Frees {
    Unsubscribe,
    Archive,
    Unarchive,
}

impl Frees {
    fn method(self) -> &'static str {
        match self {
            Self::Unsubscribe => "thread/unsubscribe",
            Self::Archive => "thread/archive",
            Self::Unarchive => "thread/unarchive",
        }
    }
}

/// A fork that has yet to open.
pub(super) struct NewFork {
    /// Without what is left to do, which [`NewFork::told`] adds.
    made: ForkMade,
    /// The person's own profile, by its name where that is known, if the fork
    /// has yet to get it.
    profile: Option<Option<String>>,
    /// The goal its own process sets going, by its identity.
    goal: Option<Value>,
    /// How many requests about its mode and goal Codex has yet to answer.
    waits: usize,
    /// What Codex was asked last to free it, once it has its mode.
    frees: Option<Frees>,
    /// Its goal goes on once the mode is there. The person may have just ended
    /// this chat's.
    goal_goes_on: bool,
    /// When it goes on without the answers.
    until: Instant,
    /// It takes an edited message, whose asker is told of it.
    edited: bool,
}

impl Codex {
    /// Codex made a fork, as `answer` tells.
    pub(super) fn fork_made(&mut self, answer: &Value, step: &mut Step) -> Result<(), String> {
        self.prepare_fork(answer, false, step)
    }

    /// The same for one that takes an edited message, once it is known to end
    /// before that. Its goal stays paused, as the message has yet to be sent.
    pub(super) fn edited_fork_made(
        &mut self,
        answer: &Value,
        step: &mut Step,
    ) -> Result<(), String> {
        self.prepare_fork(answer, true, step)
    }

    /// Whether a fork has yet to open.
    pub(super) fn fork_waits(&self) -> bool {
        !self.forks.is_empty()
    }

    pub(super) fn edited_fork_waits(&self) -> bool {
        self.forks.iter().any(|fork| fork.edited)
    }

    fn prepare_fork(
        &mut self,
        answer: &Value,
        edited: bool,
        step: &mut Step,
    ) -> Result<(), String> {
        let id = string(&answer["thread"], "id")?;
        if uuid::Uuid::parse_str(id).is_err() || self.thread.as_deref() == Some(id) {
            return Err("Codex did not create a distinct conversation".into());
        }
        let mode = self.mode_of_fork().map(str::to_owned);
        let same = !self.earlier_mode_pending()
            && mode.as_deref() == self.reported_mode()
            && self
                .confirmed_policy
                .settings()
                .is_some_and(|(approval, sandbox)| {
                    answer["approvalPolicy"] == *approval && answer["sandbox"] == *sandbox
                });
        let profile = mode
            .as_deref()
            .filter(|mode| !gives_full_access(mode))
            .and_then(|_| self.confirmed_policy.left_by_fork(answer))
            .map(|name| name.map(str::to_owned));
        let mut fork = NewFork {
            made: ForkMade {
                id: id.to_owned(),
                permission_mode: mode,
                confirmed: same,
                left_to_do: String::new(),
            },
            profile,
            goal: None,
            waits: 0,
            frees: None,
            goal_goes_on: !edited && !self.goals.ends(),
            until: Instant::now() + FORK_WAIT,
            edited,
        };
        if self.goal_goes_on(self.holds_a_goal()) || self.goals.waits() {
            self.call(
                step,
                "thread/goal/set",
                json!({"threadId":id,"status":"paused","origin":"automatic"}),
                Pending::ForkGoal { id: id.to_owned() },
            )?;
            fork.waits += 1;
            // Its copy is the same one, should Codex not say so in time.
            fork.goal_rests(self.goals.under_way());
        }
        let settings = fork.made.permission_mode.as_deref();
        if !same && let Some((approval, sandbox)) = settings.and_then(permission_settings) {
            self.call(
                step,
                "thread/settings/update",
                json!({
                    "threadId": id,
                    "approvalPolicy": approval,
                    "sandboxPolicy": {"type": sandbox},
                }),
                Pending::ForkMode { id: id.to_owned() },
            )?;
            fork.waits += 1;
        }
        let waits = fork.waits > 0;
        if waits {
            step.events.push(Event::ForkMade(fork.told(false)));
        }
        self.forks.push(fork);
        if !waits {
            self.free_fork(self.forks.len() - 1, step);
        }
        Ok(())
    }

    /// The mode a fork is to have. One chosen for the chat that allows more
    /// than it has counts only once Codex has that, as Codex can still refuse
    /// it.
    fn mode_of_fork(&self) -> Option<&str> {
        let asked = self.mode_asked_last()?;
        match self.reported_mode() {
            Some(has) if allows_more(asked, has) => Some(has),
            None if gives_full_access(asked) => None,
            _ => Some(asked),
        }
    }

    /// Codex answered whether the fork `id` has the mode.
    pub(super) fn fork_mode_answered(&mut self, id: &str, taken: bool, step: &mut Step) {
        if let Some(at) = self.fork_that_waits(id) {
            self.forks[at].made.confirmed = taken;
            self.fork_answered(at, step);
        }
    }

    /// Codex answered the pause of the fork's goal, with that where it has one.
    pub(super) fn fork_goal_answered(&mut self, id: &str, goal: Option<&Value>, step: &mut Step) {
        if let Some(at) = self.fork_that_waits(id) {
            self.forks[at].goal_rests(goal.filter(|goal| goal["status"] == "paused"));
            self.fork_answered(at, step);
        }
    }

    /// The fork `id`, unless it went on without the answers about its mode and
    /// goal.
    fn fork_that_waits(&self, id: &str) -> Option<usize> {
        self.forks
            .iter()
            .position(|fork| fork.made.id == id && fork.frees.is_none())
    }

    fn fork_answered(&mut self, at: usize, step: &mut Step) {
        let fork = &mut self.forks[at];
        fork.waits -= 1;
        if fork.waits == 0 {
            self.free_fork(at, step);
        }
    }

    /// The fork has its mode, or goes on without, and is freed for the server
    /// it opens on.
    fn free_fork(&mut self, at: usize, step: &mut Step) {
        let fork = &mut self.forks[at];
        fork.until = Instant::now() + FORK_WAIT;
        step.events.push(Event::ForkMade(fork.told(true)));
        self.ask_to_free(at, Frees::Unsubscribe, step);
    }

    fn ask_to_free(&mut self, at: usize, frees: Frees, step: &mut Step) {
        self.forks[at].frees = Some(frees);
        if let Err(reason) = self.request_to_free(at, frees, step) {
            self.open_fork(at, frees == Frees::Unarchive, Some(&reason), step);
        }
    }

    fn request_to_free(&mut self, at: usize, frees: Frees, step: &mut Step) -> Result<(), String> {
        let id = self.forks[at].made.id.clone();
        self.call(
            step,
            frees.method(),
            json!({"threadId":id}),
            Pending::ForkFrees { id, frees },
        )
    }

    /// Codex did what `frees` the fork `id`, or `refused` it. One that has
    /// opened already is no longer this process's.
    pub(super) fn fork_freed(
        &mut self,
        id: &str,
        frees: Frees,
        refused: Option<&Value>,
        step: &mut Step,
    ) {
        let Some(at) = self.forks.iter().position(|fork| fork.made.id == id) else {
            return;
        };
        if let Some(error) = refused {
            let reason = error["message"].as_str().unwrap_or("it refused");
            return self.open_fork(at, frees == Frees::Unarchive, Some(reason), step);
        }
        match frees {
            Frees::Unsubscribe => self.ask_to_free(at, Frees::Archive, step),
            Frees::Archive => self.ask_to_free(at, Frees::Unarchive, step),
            Frees::Unarchive => self.open_fork(at, false, None, step),
        }
    }

    /// Opens the fork, which can still be `archived`. `kept` is why Codex may
    /// not have freed it.
    fn open_fork(&mut self, at: usize, archived: bool, kept: Option<&str>, step: &mut Step) {
        let fork = self.forks.remove(at);
        step.events.push(Event::ForkMade(fork.told(archived)));
        if let Some(reason) = kept {
            let reason = reason.trim_end().trim_end_matches('.');
            step.events.push(Event::Error {
                message: format!(
                    "Codex may still hold the fork of this chat: {reason}. If the fork doesn't open, close this chat first."
                ),
                fatal: false,
            });
        }
        if fork.edited {
            step.branched = Some(Ok(fork.made.id));
        } else {
            step.events.push(Event::Forked(fork.made.id));
        }
    }

    /// When a fork goes on though Codex hasn't answered.
    pub(super) fn fork_deadline(&self) -> Option<Instant> {
        self.forks.iter().map(|fork| fork.until).min()
    }

    pub(super) fn fork_overdue(&mut self, now: Instant) -> Option<Step> {
        let at = self.forks.iter().position(|fork| fork.until <= now)?;
        let mut step = Step::default();
        let Some(frees) = self.forks[at].frees else {
            self.free_fork(at, &mut step);
            return Some(step);
        };
        if frees == Frees::Archive {
            // Codex can still come to that. Whether it takes this as well is
            // for the fork's own process to see.
            let _ = self.request_to_free(at, Frees::Unarchive, &mut step);
        }
        let archived = frees != Frees::Unsubscribe;
        self.open_fork(at, archived, Some("it didn't answer in time"), &mut step);
        Some(step)
    }
}

impl NewFork {
    /// `goal` is paused in the fork only until that has its mode.
    fn goal_rests(&mut self, goal: Option<&Value>) {
        self.goal = goal.filter(|_| self.goal_goes_on).map(goal::identity);
    }

    /// What is told of it, which can be `archived` when it opens.
    fn told(&self, archived: bool) -> ForkMade {
        let profile = self.profile.as_ref().map(Option::as_deref);
        ForkMade {
            left_to_do: left_to_do::told(profile, self.goal.clone(), archived),
            ..self.made.clone()
        }
    }
}
