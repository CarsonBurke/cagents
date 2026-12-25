//! A new thread holding what came before one of the reader's messages.
//!
//! Codex forks before a turn, but a version that doesn't know the field naming
//! it copies the whole thread without a word. So the turn that came before is
//! found first, and the copy is kept only when it ends with that one.
use super::*;

const FAILED: &str = "Codex couldn't start a new chat from this message. This chat is unchanged.";
const UNSETTLED: &str = "Wait for Codex to finish, then edit this message.";
const FIRST: &str = "Nothing came before this message. Start a new chat instead.";
const UNDER_WAY: &str = "A new chat is already being started from this one";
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
    /// Letting go of a copy, which nothing waits for.
    Release,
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
        if self.pending.values().any(|pending| {
            matches!(pending, Pending::BranchBefore(stage) if *stage != BranchBefore::Release)
        }) {
            return Err(UNDER_WAY.into());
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
        self.find_turn_before(None, find, step)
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
            BranchBefore::Release => {}
        }
    }

    /// Asks for the copy, on the model and effort chosen here: by itself it
    /// takes those of its last turn. The permissions are this thread's own,
    /// where Codex is told of the folder's trust as this thread was.
    fn copy_before(
        &mut self,
        turn: &str,
        last: String,
        name: String,
        step: &mut Step,
    ) -> Result<(), String> {
        let mut config = serde_json::Map::new();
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

    fn check_copy(
        &mut self,
        forked: &Value,
        last: String,
        name: String,
        step: &mut Step,
    ) -> Result<(), String> {
        // Only a thread that is surely another one may be deleted later.
        let copy = forked["thread"]["id"]
            .as_str()
            .filter(|id| uuid::Uuid::parse_str(id).is_ok())
            .filter(|id| {
                self.thread
                    .as_deref()
                    .is_some_and(|source| !source.eq_ignore_ascii_case(id))
            })
            .ok_or(FAILED)?
            .to_owned();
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

    /// Deletes `copy`, which holds other than it should or may do so.
    fn discard_copy(&mut self, copy: &str, step: &mut Step) {
        self.release_copy("thread/unsubscribe", copy, step);
        self.release_copy("thread/delete", copy, step);
        step.events.push(Event::Unbranched(FAILED.into()));
    }

    fn release_copy(&mut self, method: &str, copy: &str, step: &mut Step) {
        let release = Pending::BranchBefore(BranchBefore::Release);
        if let Err(error) = self.call(step, method, json!({"threadId":copy}), release) {
            tracing::warn!(%copy, method, %error, "cannot let go of a copied Codex thread");
        }
    }
}
