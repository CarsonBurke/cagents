//! A branch nothing was filed from, on the page that what was filed has: the
//! commits and files it adds to its base, and what its worktree holds that
//! isn't committed. The application shows it beside the list, where the
//! branch's pull request would open.

use cosmic::iced::keyboard;

use super::{
    page::{Action, Effect, Page},
    rows::Row,
};
use crate::{
    candidates::{Candidate, State},
    settings::SyntaxTheme,
    work::Item,
    work_ui::CardRef,
};

/// One branch, open.
#[derive(Debug)]
pub struct BranchPage {
    card: CardRef,
    page: Page,
    visit: u64,
}

/// What a key that no control took does on a branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchKey {
    /// Opens the branch after it in the list, or the one before.
    Step { forward: bool },
    /// Goes back to the list.
    Back,
}

impl BranchPage {
    pub(super) fn open(
        card: CardRef,
        described: Candidate,
        visit: u64,
        theme: SyntaxTheme,
    ) -> (Self, Vec<Effect>) {
        let mut page = Page::of_branch(described);
        let mut effects = page.set_theme(theme);
        effects.extend(page.refresh());
        (Self { card, page, visit }, effects)
    }

    /// The row it was opened from.
    pub fn card(&self) -> &CardRef {
        &self.card
    }

    /// What the branch is about, or its name where nothing says.
    pub fn title(&self) -> &str {
        self.page
            .candidate()
            .map_or("Branch", |described| &described.title)
    }

    /// What the answers to its reads name, so that none reaches another.
    pub fn visit(&self) -> u64 {
        self.visit
    }

    pub(super) fn page(&self) -> &Page {
        &self.page
    }

    /// Only a window that can read the branch's repository opens it.
    pub fn update(&mut self, action: Action) -> Vec<Effect> {
        self.page.update(action, true)
    }

    pub fn set_theme(&mut self, theme: SyntaxTheme) -> Vec<Effect> {
        self.page.set_theme(theme)
    }

    /// Reads the branch again when that is due, as `described` now where the
    /// list still has it.
    pub(super) fn freshen(&mut self, described: Option<Candidate>) -> Vec<Effect> {
        if let Some(described) = described {
            self.page.set_candidate(described);
        }
        self.page.freshen()
    }

    /// When its next read falls due.
    pub fn due_at(&self) -> Option<std::time::Instant> {
        self.page.due_at()
    }

    pub fn key(event: &keyboard::Event) -> Option<BranchKey> {
        use keyboard::{Event, Key, key::Named};
        let Event::KeyPressed { key, modifiers, .. } = event else {
            return None;
        };
        if !modifiers.is_empty() {
            return None;
        }
        match key {
            Key::Named(Named::ArrowDown) => Some(BranchKey::Step { forward: true }),
            Key::Named(Named::ArrowUp) => Some(BranchKey::Step { forward: false }),
            Key::Named(Named::Escape) => Some(BranchKey::Back),
            _ => None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn page_mut(&mut self) -> &mut Page {
        &mut self.page
    }
}

/// A row's branch in the words the page has for what was filed, compared with
/// `base`. `visit` tells it from any other branch open.
pub(super) fn describe(row: &Row, item: &Item, base: &str, visit: u64) -> Option<Candidate> {
    Some(Candidate {
        id: uuid::Uuid::from_u128(visit.into()),
        title: row.title.clone(),
        description: String::new(),
        project: item.project.clone(),
        worktree: item
            .worktree
            .as_ref()
            .map(|worktree| worktree.path.clone())
            .unwrap_or_default(),
        branch: item.branch.clone()?,
        base_branch: base.to_owned(),
        author: None,
        created_ms: 0,
        updated_ms: row.touched_ms,
        state: State::Open,
        channel: None,
        last_viewed_ms: None,
        worktree_gone: item.worktree.is_none(),
        session_ended: false,
    })
}
