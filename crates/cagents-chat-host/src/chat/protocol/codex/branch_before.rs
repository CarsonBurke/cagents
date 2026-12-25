//! A new thread holding what came before one of the reader's messages.
//!
//! Codex forks before a turn, but a version that doesn't know the field naming
//! it copies the whole thread without a word. So the turn that came before is
//! found first, and the copy is kept only when it ends with that one.
use super::*;
use std::time::{Duration, Instant};

const FAILED: &str = "Codex couldn't start a new chat from this message. This chat is unchanged.";
const UNSETTLED: &str = "Wait for Codex to finish, then edit this message.";
const FIRST: &str = "Nothing came before this message. Start a new chat instead.";
const TOO_LONG: &str =
    "Codex took too long to start the new chat. This chat is unchanged. Try again.";
/// How long Codex is given to make a new thread. The app waits a little
/// longer, so that it hears of the failure.
const COPY_WAIT: Duration = Duration::from_secs(60);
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
    /// Reading how the thread `copy` ends.
    Check {
        copy: String,
        last: String,
        name: String,
    },
    Name {
        copy: String,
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

/// When a copy asked for now is given up on.
pub(super) fn copy_deadline() -> Instant {
    Instant::now() + COPY_WAIT
}

impl Codex {
    pub(super) fn branch_before(
        &mut self,
        item: &str,
        name: String,
        step: &mut Step,
    ) -> Result<(), String> {
        if !self.capabilities().branches_before {
            return Err(chat::BRANCHES_ELSEWHERE.into());
        }
        if self.activity.is_busy() || self.compaction_pending() {
            return Err(UNSETTLED.into());
        }
        // The app is told only of a thread, not of which request made it.
        let forking = |pending: &Pending| matches!(pending, Pending::Fork { .. });
        if self.edit_under_way() || self.pending.values().any(forking) {
            return Err(chat::BRANCH_UNDER_WAY.into());
        }
        let (turn, _) = chat::unanswered::message_key(crate::agent::Provider::Codex, item)
            .and_then(|message| message.split_once('/'))
            .ok_or(FAILED)?;
        let find = BranchBefore::Find {
            turn: turn.into(),
            name,
            passed: false,
            pages: 1,
        };
        self.edit_deadline = Some(copy_deadline());
        self.find_turn_before(None, find, step)
    }

    /// Whether a thread for an edited message is still being made.
    pub(super) fn edit_under_way(&self) -> bool {
        self.pending
            .values()
            .any(|pending| matches!(pending, Pending::BranchBefore(stage) if stage.under_way()))
    }

    /// The request for a new thread that is given up on first, and when.
    pub(super) fn next_copy_due(&self) -> Option<(&str, Instant)> {
        self.pending
            .iter()
            .filter_map(|(id, pending)| {
                let at = match pending {
                    Pending::Fork { deadline } => *deadline,
                    Pending::BranchBefore(stage) if stage.under_way() => self.edit_deadline?,
                    _ => return None,
                };
                Some((id.as_str(), at))
            })
            .min_by_key(|(_, at)| *at)
    }

    /// Gives up on a new thread that Codex has taken too long to make. Its
    /// answer, should it still come, opens nothing.
    pub(super) fn expire_copy(&mut self, now: Instant) -> Option<Step> {
        let (id, _) = self.next_copy_due().filter(|(_, at)| *at <= now)?;
        let id = id.to_owned();
        let pending = self.pending.get_mut(&id)?;
        let rest = match pending {
            Pending::Fork { .. } | Pending::BranchBefore(BranchBefore::Copy { .. }) => {
                BranchBefore::Late
            }
            _ => BranchBefore::Release,
        };
        let given_up = std::mem::replace(pending, Pending::BranchBefore(rest));
        tracing::warn!("Codex took too long to start a chat from this one");
        let mut step = Step::default();
        match given_up {
            // It holds what it should, and only its name is late.
            Pending::BranchBefore(BranchBefore::Name { copy }) => {
                self.open_copy(copy, &mut step);
                return Some(step);
            }
            Pending::BranchBefore(BranchBefore::Check { copy, .. }) => {
                self.delete_copy(&copy, &mut step);
            }
            // Like Codex's own refusal of it, that is the chat's to show.
            Pending::Fork { .. } => step.events.push(Event::Error {
                message: TOO_LONG.into(),
                fatal: false,
            }),
            _ => {}
        }
        step.events.push(Event::Unbranched(TOO_LONG.into()));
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
            BranchBefore::Check { copy, last, name } => {
                if result["data"][0]["id"].as_str() == Some(last.as_str()) {
                    self.name_copy(copy, &name, step);
                } else {
                    tracing::warn!(%copy, "Codex copied a thread past the turn it was to stop before");
                    self.discard_copy(&copy, step);
                }
                Ok(())
            }
            BranchBefore::Name { copy } => {
                self.open_copy(copy, step);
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
            step.events.push(Event::Unbranched(reason));
        }
    }

    pub(super) fn branch_refused(&mut self, stage: BranchBefore, error: &Value, step: &mut Step) {
        tracing::warn!(%error, "Codex refused a step of starting a chat from a message");
        match stage {
            BranchBefore::Find { .. } | BranchBefore::Copy { .. } => {
                step.events.push(Event::Unbranched(FAILED.into()));
            }
            BranchBefore::Check { copy, .. } => self.discard_copy(&copy, step),
            // It holds what it should, and the app names it by itself.
            BranchBefore::Name { copy } => self.open_copy(copy, step),
            BranchBefore::Late | BranchBefore::Release => {}
        }
    }

    /// Asks for the copy, on the model and effort chosen here: by itself it
    /// takes the account's defaults. The permissions are this thread's own,
    /// where Codex is told of the folder's trust as this thread was.
    fn copy_before(
        &mut self,
        turn: &str,
        last: String,
        name: String,
        step: &mut Step,
    ) -> Result<(), String> {
        let mut config = serde_json::Map::new();
        // Let go of the copy at once when this connection does. Codex would
        // hold it for a minute, and the new chat's own Codex can't open it
        // while it does.
        config.insert("thread_unload_delay_secs".into(), json!(0));
        if let Some(projects) = &self.projects {
            config.insert("projects".into(), projects.clone());
        }
        if let Some(effort) = &self.reasoning {
            config.insert(REASONING_EFFORT_KEY.into(), json!(effort));
        }
        self.call(
            step,
            "thread/fork",
            json!({
                "threadId": self.thread,
                "beforeTurnId": turn,
                "excludeTurns": true,
                "deferGoalContinuation": true,
                "model": self.selected,
                "serviceTier": self.service_tier,
                "config": config,
            }),
            Pending::BranchBefore(BranchBefore::Copy { last, name }),
        )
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

    fn name_copy(&mut self, copy: String, name: &str, step: &mut Step) {
        let naming = BranchBefore::Name { copy: copy.clone() };
        let asked = self.call(
            step,
            "thread/name/set",
            json!({"threadId":copy,"name":name}),
            Pending::BranchBefore(naming),
        );
        if asked.is_err() {
            self.open_copy(copy, step);
        }
    }

    /// The new chat is `copy`, which this connection has no more to do with.
    fn open_copy(&mut self, copy: String, step: &mut Step) {
        self.release_copy("thread/unsubscribe", &copy, step);
        step.events.push(Event::Forked(copy));
    }

    /// Deletes `copy`, which holds other than it should or may do so, and says
    /// that no chat was started.
    fn discard_copy(&mut self, copy: &str, step: &mut Step) {
        self.delete_copy(copy, step);
        step.events.push(Event::Unbranched(FAILED.into()));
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
