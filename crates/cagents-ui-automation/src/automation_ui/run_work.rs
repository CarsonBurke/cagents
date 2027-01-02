//! The pull requests and worktrees a run's chat worked on, as its page lists
//! them. They are read from the chat rather than from what its agent says it
//! did, so the reader sees what to review and what was left without opening
//! the chat.

use super::*;
use crate::model::TerminalId;
use crate::ui_controls::{ReferenceKind, ReferenceState, WorktreePullRequestState, among_rows};

/// What the chat of a run worked on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunWork {
    pub items: Vec<WorkItem>,
    /// Issues the chat named, the latest first: those it filed among those it
    /// only read about, which nothing tells apart.
    pub issues: Vec<NamedIssue>,
    /// How many more it named.
    pub more_issues: usize,
    /// Why some of it may be missing, when it may be.
    pub note: Option<String>,
    /// That there are no `items` doesn't mean there was no such work: the chat
    /// could not be read, which `note` says, or GitHub may not have answered
    /// for all that it names.
    pub unknown: bool,
}

/// An issue the chat named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedIssue {
    pub title: String,
    /// Its state, while a recent enough read confirms it.
    pub state: Option<ReferenceState>,
    /// Its number and how it stands.
    pub facts: String,
    pub url: String,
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
        let (heading, issues_heading) = match run.definition.session_mode {
            SessionMode::Fresh => ("What its chat worked on", "Issues its chat named"),
            SessionMode::Reuse => (
                "What its chat worked on, over all its runs",
                "Issues its chat named, over all its runs",
            ),
        };
        let mut list = widget::column::with_capacity(work.items.len() + work.issues.len() + 5);
        if !work.items.is_empty() || !work.unknown || work.issues.is_empty() {
            list = list.push(among_rows(crate::design::caption(heading)));
        }
        for item in &work.items {
            list = list.push(work_row(item));
        }
        if work.items.is_empty() && !work.unknown {
            list = list.push(among_rows(crate::design::caption(
                "No pull requests or edited worktrees found",
            )));
        }
        if !work.issues.is_empty() {
            list = list.push(among_rows(crate::design::caption(issues_heading)));
        }
        for issue in &work.issues {
            list = list.push(issue_row(issue));
        }
        if work.more_issues > 0 {
            list = list.push(among_rows(crate::design::caption(format!(
                "{} more in its chat",
                work.more_issues
            ))));
        }
        if let Some(note) = &work.note {
            list = list.push(among_rows(crate::design::caption(note.as_str())));
        }
        Some(list.spacing(space::XXS).into())
    }
}

fn issue_row(issue: &NamedIssue) -> Element<'_, Action> {
    crate::ui_controls::list_row(None, issue.title.as_str())
        .icon_element(crate::ui_controls::reference_state_glyph(
            ReferenceKind::Issue,
            issue.state,
            crate::design::ROW_ICON_SIZE,
        ))
        .caption(issue.facts.as_str())
        .name(format!("Open issue {}", issue.title))
        .description(issue.facts.as_str())
        .on_press(Action::OpenLink(issue.url.clone()))
        .into()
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

        // Issues alone, before GitHub answered for the rest.
        state.set_run_work(Some(RunWork {
            issues: vec![NamedIssue {
                title: "Scrolling jumps".into(),
                state: Some(ReferenceState::Issue(crate::work::IssueState::Open)),
                facts: "#31 · Open".into(),
                url: "https://github.com/me/repo/issues/31".into(),
            }],
            more_issues: 2,
            unknown: true,
            ..Default::default()
        }));
        for part in ["Issues its chat named", "#31 · Open", "2 more in its chat"] {
            assert!(says(&state, part), "{part}");
        }
        assert!(!says(&state, "No pull requests") && !says(&state, "worked on"));
        assert!(buttons(&state, 900.0).contains(&("Open issue Scrolling jumps".to_owned(), true)));

        assert!(!says(&state, "Label the new issues."));
        state.update(Action::ToggleRunPrompt);
        assert!(says(&state, "Label the new issues."));
        state.update(Action::ToggleRunPrompt);
        assert!(!says(&state, "Label the new issues."));
    }

    /// The headings and the notes start where the rows' icons do.
    #[test]
    fn what_stands_between_a_runs_rows_starts_on_their_icons_line() {
        let state = State {
            run: Some(run_of(&automation())),
            run_work: Some(RunWork {
                items: vec![WorkItem::PullRequest {
                    title: "Label issues".into(),
                    state: Some(WorktreePullRequestState::Open),
                    facts: "Opened #12 · Open".into(),
                    url: "https://github.com/me/repo/pull/12".into(),
                }],
                issues: vec![NamedIssue {
                    title: "Scrolling jumps".into(),
                    state: None,
                    facts: "#31".into(),
                    url: "https://github.com/me/repo/issues/31".into(),
                }],
                more_issues: 2,
                note: Some("GitHub did not answer.".into()),
                unknown: false,
            }),
            ..Default::default()
        };
        let outline = Outline::of(&state, 900.0, 700.0);
        let icons = outline.text("Label issues").x - crate::design::list::TEXT_INDENT;
        for words in [
            "What its chat worked on",
            "Issues its chat named",
            "2 more in its chat",
            "GitHub did not answer.",
        ] {
            let starts = outline.text(words).x;
            assert!((starts - icons).abs() <= 0.5, "{words}: {starts}, {icons}");
        }
    }
}
