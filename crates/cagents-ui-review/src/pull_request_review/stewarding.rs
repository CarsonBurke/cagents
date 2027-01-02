//! The open pull request in the steward queue: its state there, and marking
//! it for an agent to take on. The shell changes the queue and hands the
//! review each newer one.

use super::*;
use crate::{
    candidates::{
        items::ItemRef,
        steward::{Entry, Queue, Request},
    },
    interaction::tooltip,
    steward_ui::{self, Landing},
};

impl State {
    /// Takes the steward queue as it is now, for a shell that carries out
    /// [`Effect::Steward`]; `None` hides all there is of it here.
    pub fn set_steward(&mut self, queue: steward_ui::Shared) {
        self.steward = queue;
        // It came about since, so why it failed is no longer so.
        if self.failed_press() == Some(&Pressed::Steward) && self.steward_is_as_asked() {
            self.notice = None;
        }
    }

    /// Whether the queue is what was last asked for here, whoever did it.
    fn steward_is_as_asked(&self) -> bool {
        let (Some(queue), Some(asked)) = (self.steward.as_deref(), &self.steward_asked) else {
            return false;
        };
        match asked {
            steward_ui::Command::Ask(Request::Mark { items, mode }) => {
                items.iter().all(|item| {
                    // A finished one was to be queued again.
                    queue.of(item).is_some_and(|entry| {
                        entry.mode == *mode && entry.finished_at_unix_ms.is_none()
                    })
                })
            }
            steward_ui::Command::Ask(Request::Remove { ids }) => {
                queue.entries.iter().all(|entry| !ids.contains(&entry.id))
            }
            steward_ui::Command::StopRun { firing, .. } => !queue
                .entries
                .iter()
                .any(|entry| entry.firing == Some(*firing) && entry.is_held()),
            steward_ui::Command::Ask(Request::Read | Request::Move { .. })
            | steward_ui::Command::OpenAgent(_)
            | steward_ui::Command::OpenPrMerger => false,
        }
    }

    pub fn report_steward_error(&mut self, what: &str, error: &str) {
        // The queue can say it was done before an answer that was lost does.
        if self.steward_is_as_asked() {
            return;
        }
        self.keep_notice(
            Pressed::Steward,
            format!("{what} {}", design::failure_cause(error)),
        );
    }

    pub(super) fn queue_item(&self) -> Option<ItemRef> {
        let target = self.target.as_ref()?;
        let pull_request = &target.pull_request;
        let mut item =
            ItemRef::of_pull_request(pull_request.url.to_string(), &pull_request.head_ref_name);
        // A branch queued before its pull request opened has no pull request
        // URL yet and matches only by `(project, key)`. Carry this project's
        // key when the open pull request comes from the same repository, never
        // for a fork or a finished pull request whose branch name may now hold
        // other work.
        if pull_request.state.0 == "OPEN"
            && pull_request.belongs_to_head(&target.repository)
            && target.worktree.is_absolute()
        {
            item.project = target.worktree.clone();
        }
        Some(item)
    }

    /// Whether a bot takes this project's work. The item names no project where
    /// its branch is a fork's.
    pub(super) fn steward_takes(&self, queue: &Queue) -> bool {
        self.target
            .as_ref()
            .is_some_and(|target| queue.taken.includes(&target.worktree))
    }

    /// The queue with its entry of this pull request.
    fn stewarded(&self) -> Option<(&Queue, &Entry)> {
        let queue = self.steward.as_deref()?;
        Some((queue, queue.of(&self.queue_item()?)?))
    }

    pub(super) fn is_stewarded(&self) -> bool {
        self.stewarded().is_some()
    }

    fn landing(&self) -> Option<Landing> {
        let state = &self.target.as_ref()?.pull_request.state;
        Some(if state.0 == "MERGED" {
            Landing::Merged
        } else {
            Landing::NotMerged
        })
    }

    /// Whether there is something to do with it in the queue: while it is
    /// open, or still there.
    fn offers_stewarding(&self) -> bool {
        self.steward.is_some()
            && self.target.as_ref().is_some_and(|target| {
                target.pull_request.state.0 == "OPEN" || self.stewarded().is_some()
            })
    }

    /// What can be done with it in the queue, for the header's menu.
    pub(super) fn steward_choices(&self) -> Option<Vec<Element<'_, Action>>> {
        if !self.offers_stewarding() {
            return None;
        }
        let open = self
            .target
            .as_ref()
            .is_some_and(|target| target.pull_request.state.0 == "OPEN");
        let queue = self.steward.as_deref()?;
        let mut choices =
            steward_ui::choices_if(queue, &self.queue_item()?, self.steward_takes(queue));
        if !open {
            // A merged or closed pull request can still be inspected or taken
            // off the queue, never queued for stewarding anew, which setting up
            // a bot is for.
            choices.retain(|choice| {
                !matches!(
                    choice.command,
                    Some(
                        steward_ui::Command::Ask(Request::Mark { .. })
                            | steward_ui::Command::OpenPrMerger
                    )
                )
            });
            if let Some(first) = choices.first_mut() {
                first.divided = false;
            }
        }
        if choices.is_empty() {
            return None;
        }
        Some(steward_ui::popover_rows(choices, Action::Steward))
    }

    /// Its state in the queue, under what else is known of it.
    pub(super) fn steward_note(&self) -> Option<Element<'_, Action>> {
        let (queue, entry) = self.stewarded()?;
        let landing = self.landing();
        // A note the state needs is said here, where there is room for it.
        let state = steward_ui::state_text(steward_ui::line(queue, entry, landing), entry, landing);
        Some(match &entry.note {
            Some(note) => widget::column::with_children(vec![
                state,
                tooltip(
                    crate::ui_controls::FadeText::caption(note.as_str()).width(Length::Fill),
                    note.as_str(),
                ),
            ])
            .into(),
            None => state,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{super::test_support, *};
    use crate::{
        candidates::steward::{Mode, State as Stage, Taken},
        github::{GitHubActor, GitHubHeadRepository},
        steward_ui::Command,
        work::ItemKey,
    };

    fn reviewing() -> State {
        let mut state = test_support::state().0;
        drop(state.update(Action::Open(test_support::target(1))));
        test_support::finish_load(&mut state, test_support::loaded(Vec::new(), Vec::new()));
        drop(state.take_effects());
        state
    }

    fn reviewing_branch(
        project: &str,
        head_owner: Option<&str>,
        head_repo: Option<&str>,
        branch: &str,
    ) -> State {
        let mut state = reviewing();
        let target = state.target.as_mut().unwrap();
        target.worktree = PathBuf::from(project);
        let pull_request = Arc::make_mut(&mut target.pull_request);
        pull_request.head_ref_name = branch.into();
        pull_request.head_repository =
            head_repo.map(|name| GitHubHeadRepository { name: name.into() });
        pull_request.head_repository_owner = head_owner.map(|login| GitHubActor {
            login: login.into(),
            name: None,
            is_bot: false,
        });
        state
    }

    fn pre_pr_queued(project: &str, branch: &str) -> steward_ui::Shared {
        Some(Arc::new(Queue {
            entries: vec![steward_ui::test_support::entry(
                ItemRef {
                    project: PathBuf::from(project),
                    key: ItemKey::Branch(branch.into()),
                    pull_request: None,
                },
                Stage::Queued,
            )],
            ..Default::default()
        }))
    }

    #[test]
    fn only_a_shell_with_a_queue_offers_it() {
        let mut state = reviewing();
        assert!(state.steward_choices().is_none());
        state.set_steward(Some(Arc::default()));
        assert!(state.steward_choices().is_some());
        assert!(state.steward_note().is_none());
        state.set_steward(None);
        assert!(state.steward_choices().is_none());
    }

    #[test]
    fn a_choice_closes_the_menu_and_goes_to_the_shell() {
        let mut state = reviewing();
        state.set_steward(Some(Arc::default()));
        drop(state.update(Action::MoreMenu(true)));
        assert!(state.more_menu_open());
        let mark = Command::Ask(Request::Mark {
            items: vec![state.queue_item().unwrap()],
            mode: Mode::Merge,
        });
        let more = state.question_ids.more.clone();
        assert!(
            crate::ui_controls::focuses(state.update(Action::Steward(mark.clone())), &more),
            "the keyboard goes back to the menu's button"
        );
        assert!(!state.more_menu_open());
        assert_eq!(state.take_effects(), [Effect::Steward(mark)]);
    }

    /// Done elsewhere, or by the change whose answer was lost. The queue can
    /// say so before the error comes, or after.
    #[test]
    fn why_a_change_failed_goes_once_the_queue_is_as_asked() {
        let mut state = reviewing();
        let item = state.queue_item().unwrap();
        let entry = |stage| steward_ui::test_support::entry(item.clone(), stage);
        let queue = |entries| {
            Some(Arc::new(Queue {
                entries,
                ..Default::default()
            }))
        };
        let mark = |mode| {
            Command::Ask(Request::Mark {
                items: vec![item.clone()],
                mode,
            })
        };
        let (waiting, running) = (entry(Stage::Queued), entry(Stage::Running));
        let remove = Command::Ask(Request::Remove {
            ids: vec![waiting.id],
        });
        let stop = Command::StopRun {
            automation: uuid::Uuid::nil(),
            firing: running.firing.unwrap(),
        };
        let done = vec![entry(Stage::Done)];
        for (asked, before, after) in [
            (mark(Mode::Soft), vec![], vec![waiting.clone()]),
            (mark(Mode::Soft), done.clone(), vec![waiting.clone()]),
            (remove, vec![waiting.clone()], vec![]),
            (stop, vec![running], done),
        ] {
            for told_first in [false, true] {
                state.set_steward(queue(before.clone()));
                drop(state.update(Action::Steward(asked.clone())));
                if told_first {
                    state.set_steward(queue(after.clone()));
                }
                state.report_steward_error("It couldn’t be changed.", "No answer.");
                assert_eq!(state.notice.is_none(), told_first, "{asked:?}");
                if !told_first {
                    state.set_steward(queue(before.clone()));
                    assert!(state.notice.is_some(), "nothing changed: {asked:?}");
                    state.set_steward(queue(after.clone()));
                    assert_eq!(state.notice, None, "{asked:?}");
                }
            }
        }

        // It is in the queue, but not to be merged as was asked.
        drop(state.update(Action::Steward(mark(Mode::Merge))));
        state.set_steward(queue(vec![waiting]));
        state.report_steward_error("It couldn’t be changed.", "No answer.");
        assert!(state.notice.is_some());
    }

    #[test]
    fn a_closed_one_shows_what_became_of_it_and_is_not_offered_anew() {
        for closed_state in ["MERGED", "CLOSED"] {
            let mut state = reviewing();
            state.set_steward(Some(Arc::default()));
            let target = state.target.as_mut().unwrap();
            Arc::make_mut(&mut target.pull_request).state.0 = closed_state.into();
            assert!(!state.offers_stewarding());
            assert!(state.steward_choices().is_none());

            let item = state.queue_item().unwrap();
            for has_agent in [true, false] {
                let mut entry = steward_ui::test_support::entry(item.clone(), Stage::Done);
                entry.agent = has_agent.then(crate::model::AgentId::new);
                let taken = if has_agent {
                    Taken::Everywhere
                } else {
                    Taken::NOTHING
                };
                state.set_steward(Some(Arc::new(Queue {
                    entries: vec![entry],
                    taken,
                })));
                assert!(state.offers_stewarding());
                assert!(state.steward_note().is_some());
                let texts = crate::pull_request_review::tests::element_texts(
                    state.more_choices(false, false),
                );
                assert!(
                    texts.iter().any(|text| text == "Take off the queue"),
                    "{closed_state} (has_agent={has_agent}): {texts:?}"
                );
                assert_eq!(
                    texts.iter().any(|text| text == "Open its chat"),
                    has_agent,
                    "{closed_state} (has_agent={has_agent}): {texts:?}"
                );
                assert!(
                    !texts
                        .iter()
                        .any(|text| text.starts_with("Steward") || text == "Set up PR merger"),
                    "{closed_state} (has_agent={has_agent}): {texts:?}"
                );
            }
        }
    }

    #[test]
    fn a_same_repo_pull_request_matches_a_branch_queued_before_it_opened() {
        let mut state = reviewing_branch("/repo/.git", Some("o"), Some("r"), "feat");
        state.set_steward(pre_pr_queued("/repo/.git", "feat"));
        assert!(state.stewarded().is_some());
        assert!(state.steward_note().is_some());
        let labels: Vec<_> = steward_ui::choices(
            state.steward.as_deref().unwrap(),
            &state.queue_item().unwrap(),
        )
        .into_iter()
        .map(|choice| choice.label)
        .collect();
        assert_eq!(labels, ["Steward and merge", "Take off the queue"]);
    }

    #[test]
    fn an_external_fork_pull_request_does_not_match_a_local_queued_branch() {
        for (owner, repo) in [(Some("fork"), Some("r")), (None, None)] {
            let mut state = reviewing_branch("/repo/.git", owner, repo, "feat");
            state.set_steward(pre_pr_queued("/repo/.git", "feat"));
            assert!(state.queue_item().unwrap().project.as_os_str().is_empty());
            assert!(state.stewarded().is_none());
            assert!(state.steward_note().is_none());
        }
    }

    #[test]
    fn a_forks_pull_request_is_stewarded_where_a_bot_takes_its_projects_work() {
        for (taken, marks) in [
            (Taken::Projects(vec!["/repo/.git".into()]), true),
            (Taken::Projects(vec!["/other/.git".into()]), false),
        ] {
            let mut state = reviewing_branch("/repo/.git", Some("fork"), Some("r"), "feat");
            state.set_steward(Some(Arc::new(Queue {
                taken,
                ..Default::default()
            })));
            let texts =
                crate::pull_request_review::tests::element_texts(state.more_choices(false, false));
            assert_eq!(texts.iter().any(|text| text == "Steward"), marks);
            assert_eq!(texts.iter().any(|text| text == "Set up PR merger"), !marks);
            assert_eq!(
                matches!(
                    state.steward_toggle(),
                    Some(Command::Ask(Request::Mark { .. }))
                ),
                marks
            );
        }
    }

    #[test]
    fn another_projects_queued_branch_does_not_match() {
        let mut state = reviewing_branch("/repo/.git", Some("o"), Some("r"), "feat");
        state.set_steward(pre_pr_queued("/other/.git", "feat"));
        assert!(state.stewarded().is_none());
        assert!(state.steward_note().is_none());
    }

    #[test]
    fn a_finished_pull_request_does_not_match_a_local_queued_branch() {
        let mut state = reviewing_branch("/repo/.git", Some("o"), Some("r"), "feat");
        let target = state.target.as_mut().unwrap();
        Arc::make_mut(&mut target.pull_request).state.0 = "MERGED".into();
        state.set_steward(pre_pr_queued("/repo/.git", "feat"));
        assert!(state.queue_item().unwrap().project.as_os_str().is_empty());
        assert!(state.stewarded().is_none());
        assert!(state.steward_note().is_none());
        assert!(!state.offers_stewarding());
    }
}
