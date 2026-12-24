//! The pull requests and worktrees a run's chat worked on, as its page lists
//! them. They are read from the chat rather than from what its agent says it
//! did, so the reader sees what to review and what was left without opening
//! the chat.

use super::*;
use crate::model::TerminalId;
use crate::ui_controls::WorktreePullRequestState;

/// What the chat of a run worked on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunWork {
    pub items: Vec<WorkItem>,
    /// Why some of it may be missing, when it may be.
    pub note: Option<String>,
    /// The chat could not be read, which `note` says.
    pub unknown: bool,
}

/// One pull request or worktree the chat worked on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkItem {
    PullRequest {
        title: String,
        /// Its state, while a recent enough read confirms it.
        state: Option<WorktreePullRequestState>,
        /// What the chat did with it, how it stands and what isn't in it.
        facts: String,
        url: String,
    },
    Worktree {
        branch: String,
        /// What of its changes is still uncommitted, and where it is.
        facts: String,
    },
}

impl State {
    /// The chat whose work the open run's page lists: that of a run that has
    /// started one.
    pub fn run_chat(&self) -> Option<TerminalId> {
        let run = self.run.as_ref()?;
        run.run.as_ref()?;
        match run.agent.as_ref()?.session.as_ref()? {
            crate::agent_execution::HostedSession::Chat(session) => Some(session.id),
            crate::agent_execution::HostedSession::Terminal(_) => None,
        }
    }

    /// Shows `work` as that of [`State::run_chat`]; `None` until it is read.
    pub fn set_run_work(&mut self, work: Option<RunWork>) {
        self.run_work = work;
    }

    /// The work the run's chat did. Nothing is said while it is not read, as
    /// from a daemon that can't: that is not the same as none.
    pub(super) fn run_work<'a>(&'a self, run: &RunDetail) -> Option<Element<'a, Action>> {
        let work = self.run_work.as_ref()?;
        // Its chat may have gone on after the run, with other runs or with
        // the person.
        let heading = match run.definition.session_mode {
            SessionMode::Fresh => "What its chat worked on",
            SessionMode::Reuse => "What its chat worked on, over all its runs",
        };
        let mut list = widget::column::with_capacity(work.items.len() + 2)
            .push(crate::design::caption(heading));
        for item in &work.items {
            list = list.push(work_row(item));
        }
        if work.items.is_empty() && !work.unknown {
            list = list.push(crate::design::caption(
                "No pull requests or edited worktrees found",
            ));
        }
        if let Some(note) = &work.note {
            list = list.push(crate::design::caption(note.as_str()));
        }
        Some(list.spacing(space::XXS).into())
    }
}

fn work_row(item: &WorkItem) -> Element<'_, Action> {
    match item {
        WorkItem::PullRequest {
            title,
            state,
            facts,
            url,
        } => crate::ui_controls::list_row(None, title.as_str())
            .icon_element(crate::ui_controls::pull_request_state_glyph(
                *state,
                crate::design::ROW_ICON_SIZE,
            ))
            .caption(facts.as_str())
            .name(format!("Open pull request {title}"))
            .description(facts.as_str())
            .on_press(Action::OpenLink(url.clone()))
            .into(),
        // Its changes are read in its chat, which Open agent opens.
        WorkItem::Worktree { branch, facts } => widget::column::with_capacity(2)
            .push(crate::design::body(branch.as_str()))
            .push(crate::design::caption(facts.as_str()))
            .padding([space::XS, crate::design::list::INSET])
            .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        test_support::automation,
        tests::{Outline, buttons, run_of},
    };
    use super::*;

    #[test]
    fn a_run_page_lists_the_work_of_its_chat_and_the_prompt_it_was_sent() {
        let mut detail = run_of(&automation());
        detail.prompt = Some("Label the new issues.".into());
        let mut state = State {
            run: Some(detail),
            ..Default::default()
        };
        let says = |state: &State, part: &str| Outline::of(state, 900.0, 700.0).says(part);
        assert!(!says(&state, "worked on"), "nothing was read yet");
        state.set_run_work(Some(RunWork::default()));
        assert!(says(&state, "No pull requests or edited worktrees found"));
        state.set_run_work(Some(RunWork {
            note: Some("This chat's transcript could not be found.".into()),
            unknown: true,
            ..Default::default()
        }));
        assert!(!says(&state, "No pull requests"));
        assert!(says(&state, "transcript could not be found"));
        state.set_run_work(Some(RunWork {
            items: vec![
                WorkItem::PullRequest {
                    title: "Label issues".into(),
                    state: Some(WorktreePullRequestState::Open),
                    facts: "Opened #12 · Open".into(),
                    url: "https://github.com/me/repo/pull/12".into(),
                },
                WorkItem::Worktree {
                    branch: "labels".into(),
                    facts: "Edited files here · 2 uncommitted changes there now · /work/labels"
                        .into(),
                },
            ],
            ..Default::default()
        }));
        assert!(!says(&state, "No pull requests"));
        for part in ["What its chat worked on", "Opened #12 · Open", "labels"] {
            assert!(says(&state, part), "{part}");
        }
        assert!(
            buttons(&state, 900.0).contains(&("Open pull request Label issues".to_owned(), true))
        );

        assert!(!says(&state, "Label the new issues."));
        state.update(Action::ToggleRunPrompt);
        assert!(says(&state, "Label the new issues."));
        state.update(Action::ToggleRunPrompt);
        assert!(!says(&state, "Label the new issues."));
    }
}
