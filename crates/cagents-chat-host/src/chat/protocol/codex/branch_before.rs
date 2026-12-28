//! A new thread holding what came before one of the reader's messages.
//!
//! Codex forks before a turn, but a version that doesn't know the field naming
//! it copies the whole thread without a word. So the turn that came before is
//! found first, and the copy is kept only when it ends with that one. From
//! there on it is a fork like any other ([`super::fork`]), but for its goal,
//! which stays paused: the edited message has yet to be sent there.
use super::*;
use std::time::{Duration, Instant};

const FAILED: &str = "Codex couldn't start a new chat from this message. This chat is unchanged.";
const UNSETTLED: &str = "Wait for Codex to finish, then edit this message.";
const FIRST: &str = "Nothing came before this message. Start a new chat instead.";
const TOO_LONG: &str =
    "Codex took too long to start the new chat. This chat is unchanged. Try again.";
/// How long Codex is given to make a new thread. What a fork is told before it
/// opens can take ten seconds more, and the app waits longer than both.
const COPY_WAIT: Duration = Duration::from_secs(55);
/// Turns asked for at once, by their IDs alone.
const PAGE: usize = 100;
/// The most pages read, should Codex never say that a list has ended.
const MAX_PAGES: usize = 200;

/// What a request made for the new thread is for.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum BranchBefore {
    /// Finding the turn that came before `turn`, from the newest back.
    Find {
        turn: String,
        name: String,
        /// Whether an earlier page ended with `turn`.
        passed: bool,
        pages: usize,
    },
    /// The copy, which has to end with the turn `last`.
    Copy {
        last: String,
        name: String,
    },
    /// Reading how the thread `copy` ends, which Codex `made` as it answered.
    Check {
        copy: String,
        made: Value,
        last: String,
        name: String,
    },
    Name {
        made: Value,
    },
    /// A copy given up on, which is deleted should Codex still make it.
    Late,
    /// Letting go of a copy, or a step given up on, which nothing waits for.
    Release,
}

impl BranchBefore {
    fn under_way(&self) -> bool {
        !matches!(self, Self::Late | Self::Release)
    }
}

impl Codex {
    pub(super) fn edit_before(&mut self, item: &str, name: &str) -> Result<Step, String> {
        if !self.ready {
            return Err("Codex native connection is not ready".into());
        }
        // The copy goes on with this thread's permissions, as a fork does.
        let fork = Command::Branch { id: None };
        self.has_mode_for(&fork)?;
        if !self.direct_input || self.is_child {
            return Err(chat::BRANCHES_ELSEWHERE.into());
        }
        if self.activity.is_busy() || self.compaction_pending() {
            return Err(UNSETTLED.into());
        }
        self.takes_work(&fork)?;
        // The app is told only of a thread, not of which request made it.
        let forking = |pending: &Pending| matches!(pending, Pending::Fork);
        if self.edit_under_way() || self.fork_waits() || self.pending.values().any(forking) {
            return Err(chat::BRANCH_UNDER_WAY.into());
        }
        let (turn, _) = chat::unanswered::message_key(crate::agent::Provider::Codex, item)
            .and_then(|message| message.split_once('/'))
            .ok_or(FAILED)?;
        let find = BranchBefore::Find {
            turn: turn.into(),
            name: name.into(),
            passed: false,
            pages: 1,
        };
        let mut step = Step::default();
        self.edit_deadline = Some(Instant::now() + COPY_WAIT);
        self.find_turn_before(None, find, &mut step)?;
        Ok(step)
    }

    /// Whether a thread for an edited message is still to open.
    pub(super) fn edit_under_way(&self) -> bool {
        self.edit_request().is_some() || self.edited_fork_waits()
    }

    /// The request that thread waits for, while it isn't a fork yet.
    fn edit_request(&self) -> Option<&str> {
        self.pending.iter().find_map(|(id, pending)| {
            matches!(pending, Pending::BranchBefore(stage) if stage.under_way())
                .then_some(id.as_str())
        })
    }

    /// When that request is given up on.
    pub(super) fn edit_due(&self) -> Option<Instant> {
        self.edit_request().and(self.edit_deadline)
    }

    /// Gives up on a new thread that Codex has taken too long to make. Its
    /// answer, should it still come, opens nothing.
    pub(super) fn edit_overdue(&mut self, now: Instant) -> Option<Step> {
        self.edit_due().filter(|at| *at <= now)?;
        let id = self.edit_request()?.to_owned();
        let Some(Pending::BranchBefore(stage)) = self.pending.get_mut(&id) else {
            return None;
        };
        let rest = match stage {
            BranchBefore::Copy { .. } => BranchBefore::Late,
            _ => BranchBefore::Release,
        };
        tracing::warn!("Codex took too long to start a chat from this one");
        let mut step = Step::default();
        match std::mem::replace(stage, rest) {
            // It holds what it should, and only its name is late.
            BranchBefore::Name { made } => {
                self.open_copy(&made, &mut step);
                return Some(step);
            }
            BranchBefore::Check { copy, .. } => self.delete_copy(&copy, &mut step),
            _ => {}
        }
        step.branched = Some(Err(TOO_LONG.into()));
        Some(step)
    }

    fn find_turn_before(
        &mut self,
        cursor: Option<&str>,
        find: BranchBefore,
        step: &mut Step,
    ) -> Result<(), String> {
        self.call(
            step,
            "thread/turns/list",
            json!({"threadId":self.thread,"cursor":cursor,"limit":PAGE,"sortDirection":"desc","itemsView":"notLoaded"}),
            Pending::BranchBefore(find),
        )
    }

    /// Codex did what `stage` asked. Whatever is wrong with its answer is the
    /// asker's to be told, and no failure of this thread.
    pub(super) fn branch_answered(&mut self, stage: BranchBefore, result: &Value, step: &mut Step) {
        let done = match stage {
            BranchBefore::Find {
                turn,
                name,
                passed,
                pages,
            } => {
                let mut turns = result["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|turn| turn["id"].as_str());
                let passed = passed || turns.any(|id| id == turn);
                match (turns.next(), result["nextCursor"].as_str()) {
                    (Some(last), _) => self.copy_before(&turn, last.into(), name, step),
                    (None, Some(cursor)) if pages < MAX_PAGES => {
                        let find = BranchBefore::Find {
                            turn,
                            name,
                            passed,
                            pages: pages + 1,
                        };
                        self.find_turn_before(Some(cursor), find, step)
                    }
                    (None, None) if passed => Err(FIRST.into()),
                    _ => Err(FAILED.into()),
                }
            }
            BranchBefore::Copy { last, name } => self.check_copy(result, last, name, step),
            BranchBefore::Check {
                copy,
                made,
                last,
                name,
            } => {
                if result["data"][0]["id"].as_str() == Some(last.as_str()) {
                    self.name_copy(&copy, made, &name, step);
                } else {
                    tracing::warn!(%copy, "Codex copied a thread past the turn it was to stop before");
                    self.discard_copy(&copy, step);
                }
                Ok(())
            }
            BranchBefore::Name { made } => {
                self.open_copy(&made, step);
                Ok(())
            }
            BranchBefore::Late => {
                if let Some(copy) = self.copy_made(result) {
                    self.delete_copy(&copy, step);
                }
                Ok(())
            }
            BranchBefore::Release => Ok(()),
        };
        if let Err(reason) = done {
            step.branched = Some(Err(reason));
        }
    }

    pub(super) fn branch_refused(&mut self, stage: BranchBefore, error: &Value, step: &mut Step) {
        tracing::warn!(%error, "Codex refused a step of starting a chat from a message");
        match stage {
            BranchBefore::Find { .. } | BranchBefore::Copy { .. } => {
                step.branched = Some(Err(FAILED.into()));
            }
            BranchBefore::Check { copy, .. } => self.discard_copy(&copy, step),
            // It holds what it should, and the app names it by itself.
            BranchBefore::Name { made } => self.open_copy(&made, step),
            BranchBefore::Late | BranchBefore::Release => {}
        }
    }

    /// Asks for the copy, with the settings any fork gets.
    fn copy_before(
        &mut self,
        turn: &str,
        last: String,
        name: String,
        step: &mut Step,
    ) -> Result<(), String> {
        let mut params = self.fork_params();
        params["beforeTurnId"] = json!(turn);
        // Codex would go on with a goal it copied at once, ahead of the pause.
        params["deferGoalContinuation"] = json!(true);
        let copy = BranchBefore::Copy { last, name };
        self.call(step, "thread/fork", params, Pending::BranchBefore(copy))
    }

    /// The thread that Codex answered a fork with. Only one that is surely
    /// another than this may be deleted later.
    fn copy_made(&self, forked: &Value) -> Option<String> {
        forked["thread"]["id"]
            .as_str()
            .filter(|id| uuid::Uuid::parse_str(id).is_ok())
            .filter(|id| {
                self.thread
                    .as_deref()
                    .is_some_and(|source| !source.eq_ignore_ascii_case(id))
            })
            .map(str::to_owned)
    }

    fn check_copy(
        &mut self,
        forked: &Value,
        last: String,
        name: String,
        step: &mut Step,
    ) -> Result<(), String> {
        let copy = self.copy_made(forked).ok_or(FAILED)?;
        let check = BranchBefore::Check {
            copy: copy.clone(),
            made: forked.clone(),
            last,
            name,
        };
        let asked = self.call(
            step,
            "thread/turns/list",
            json!({"threadId":copy,"limit":1,"sortDirection":"desc","itemsView":"notLoaded"}),
            Pending::BranchBefore(check),
        );
        if asked.is_err() {
            self.discard_copy(&copy, step);
        }
        Ok(())
    }

    fn name_copy(&mut self, copy: &str, made: Value, name: &str, step: &mut Step) {
        let naming = BranchBefore::Name { made: made.clone() };
        let asked = self.call(
            step,
            "thread/name/set",
            json!({"threadId":copy,"name":name}),
            Pending::BranchBefore(naming),
        );
        if asked.is_err() {
            self.open_copy(&made, step);
        }
    }

    /// The new chat is the thread that Codex `made`, once that has what a fork
    /// gets before it opens.
    fn open_copy(&mut self, made: &Value, step: &mut Step) {
        if let Err(error) = self.edited_fork_made(made, step) {
            tracing::warn!(%error, "cannot open a copied Codex thread");
            step.branched = Some(Err(FAILED.into()));
        }
    }

    /// Deletes `copy`, which holds other than it should or may do so, and says
    /// that no chat was started.
    fn discard_copy(&mut self, copy: &str, step: &mut Step) {
        self.delete_copy(copy, step);
        step.branched = Some(Err(FAILED.into()));
    }

    fn delete_copy(&mut self, copy: &str, step: &mut Step) {
        self.release_copy("thread/unsubscribe", copy, step);
        self.release_copy("thread/delete", copy, step);
    }

    fn release_copy(&mut self, method: &str, copy: &str, step: &mut Step) {
        let release = Pending::BranchBefore(BranchBefore::Release);
        if let Err(error) = self.call(step, method, json!({"threadId":copy}), release) {
            tracing::warn!(%copy, method, %error, "cannot let go of a copied Codex thread");
        }
    }
}
