//! Work to list, which this view's tests and the application's share.

use std::sync::Arc;

use cosmic::iced::{
    Size,
    advanced::{layout, widget::Tree},
};

use super::{Action, Effect, Folders, Listed, State};
use crate::{
    candidates::Candidate,
    work::{
        Activity, ActivitySource, Board, Column, Comparison, Forge, Head, Item, ItemKey, Project,
        PullRequest, PullRequestState, Worktree,
    },
    work_ui,
};

pub const NOW: u64 = 1_800_000_000_000;
pub const HOUR: u64 = 60 * 60 * 1000;

fn project(name: &str) -> Project {
    Project {
        repository: format!("/{name}/.git").into(),
        name: name.to_owned(),
        root: Some(format!("/{name}").into()),
        base: Some("origin/main".to_owned()),
        scanned_at_unix_ms: Some(NOW),
        scan_error: None,
        forge: Forge::NotGitHub,
    }
}

/// A branch of `project` with two commits, last touched `hours` ago.
pub fn branch(project: &str, name: &str, subject: &str, hours: u64) -> Item {
    Item {
        project: format!("/{project}/.git").into(),
        project_name: project.to_owned(),
        key: ItemKey::Branch(name.to_owned()),
        branch: Some(name.to_owned()),
        worktree: Some(Worktree {
            path: format!("/trees/{project}-{}", name.replace('/', "-")).into(),
            primary: false,
            locked: false,
            created_at_unix_ms: None,
        }),
        head: Some(Head {
            oid: "a".repeat(40),
            committed_at_unix_ms: Some(NOW - hours * HOUR),
        }),
        comparison: Some(Comparison {
            base: "origin/main".to_owned(),
            ahead: 2,
            behind: 0,
        }),
        dirty: None,
        pull_request: None,
        linear: None,
        sessions: Vec::new(),
        last_activity: Some(Activity {
            at_unix_ms: NOW - hours * HOUR,
            source: ActivitySource::Commit,
        }),
        error: None,
        column: Column::InProgress,
        derived: Column::InProgress,
        pinned: false,
        head_comparison: None,
        subject: Some(subject.to_owned()),
        summary: None,
        size: None,
    }
}

pub fn pull_request(number: u64, title: &str) -> PullRequest {
    PullRequest {
        number,
        title: title.to_owned(),
        url: format!("https://github.com/someone/something/pull/{number}"),
        state: PullRequestState::Open,
        draft: false,
        head_oid: "a".repeat(40),
        contains_local_head: true,
        checks: None,
        review: None,
        updated_at: "2026-12-01T00:00:00Z".to_owned(),
        read: None,
        size: None,
        created_at: None,
        mergeable: None,
    }
}

pub fn board(projects: &[&str], items: Vec<Item>) -> Board {
    Board {
        generated_at_unix_ms: NOW,
        stale_after_days: 7,
        projects: projects.iter().map(|name| project(name)).collect(),
        items,
        linear_unavailable: None,
    }
}

/// Reads what was filed again, which the daemon answers with this.
pub fn read(state: &mut State, answer: Result<Vec<Candidate>, String>) {
    let effects = state.update(Action::Refresh);
    let [Effect::List(ticket, _), ..] = effects[..] else {
        panic!("{effects:?}");
    };
    let answer = answer.map(|candidates| Some(Listed::new(candidates, Vec::new(), None)));
    state.update(Action::Listed(ticket, answer));
}

/// Draws the list in a view this tall, scrolled this far down.
pub fn scrolled(state: &State, down: f32, view: f32) {
    let health = crate::daemon_health::State::Responsive;
    let work = work_ui::State::default();
    let mut list = state.view(&work, Folders::default(), false, &health);
    let mut tree = Tree::new(list.as_widget());
    list.as_widget_mut().layout(
        &mut tree,
        &crate::ui_controls::accessibility_probe::headless_renderer(),
        &layout::Limits::new(Size::ZERO, Size::new(900.0, 700.0)),
    );
    state.scroll.set((down, view));
}

/// The list of a board's work and of what was filed, once both are read.
pub fn viewing(board: Board, candidates: Vec<Candidate>) -> State {
    let mut state = State::default();
    state.show_board(Some(&Arc::new(board)));
    read(&mut state, Ok(candidates));
    state
}
