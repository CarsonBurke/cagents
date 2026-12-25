//! The open picker, as the window's next process opens it again.

use super::*;

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeptResume {
    query: String,
    scope: Option<Scope>,
    chosen: Option<Chosen>,
    replace: Option<CardId>,
    asked_from: Option<CardId>,
}

/// The conversation the reader chose. One that only its agent lists has a
/// card of its own in every listing, but keeps its ID.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct Chosen {
    card: Option<CardId>,
    conversation: Option<String>,
}

impl State {
    /// What the reader chose in the window's last process, once it is listed.
    pub(super) fn returned_choice(&self) -> Option<Selection> {
        let chosen = self.returning.as_ref()?;
        let row = self.rows.iter().find(|row| {
            chosen.card == Some(row.card)
                || (chosen.conversation.is_some()
                    && chosen.conversation.as_deref() == row.conversation())
        })?;
        Some(Selection {
            card: row.card,
            listed_identity: row.identity.clone(),
        })
    }

    fn chosen(&self) -> Option<Chosen> {
        let Some(at) = self.selected else {
            return self.returning.clone();
        };
        let row = self.row_at(at)?;
        Some(Chosen {
            card: Some(row.card),
            conversation: row.conversation().map(str::to_owned),
        })
    }
}

impl Cagents {
    /// The open picker, for the window's next process.
    pub(in crate::app) fn kept_resume(&self) -> Option<KeptResume> {
        let state = &self.resume_ui;
        // JSON names no other path.
        let named = (state.scope.as_ref()).is_none_or(|scope| {
            let worktree = scope.worktree.iter();
            (scope.roots.iter())
                .chain(worktree.flat_map(|worktree| worktree.roots.iter().chain(&worktree.nested)))
                .all(|path| path.to_str().is_some())
        });
        (state.open && named).then(|| KeptResume {
            query: state.query.clone(),
            scope: state.scope.clone(),
            chosen: state.chosen(),
            replace: state.replace,
            asked_from: state.asked_from,
        })
    }

    pub(in crate::app) fn reopen_resume(&mut self, kept: KeptResume) -> Task<Message> {
        if self.workspace_inputs_blocked() {
            return Task::none();
        }
        match self.open_resume(kept.scope.clone()) {
            Some(opened) => Task::batch([opened, self.take_up_resume(kept)]),
            None => Task::none(),
        }
    }

    /// Has the picker, which just began to list, show it as `kept` says.
    fn take_up_resume(&mut self, kept: KeptResume) -> Task<Message> {
        self.resume_ui.replace = kept.replace;
        self.resume_ui.asked_from = kept.asked_from;
        let queried = self.update_resume(Action::Query(kept.query));
        self.resume_ui.returning = kept.chosen;
        queried
    }

    /// Lists again, once the window has read which accounts there are, for a
    /// picker opened before it had.
    pub(in crate::app) fn relist_resume(&mut self) -> Option<Task<Message>> {
        let state = &mut self.resume_ui;
        // Listing again would take what is being opened, and Undo for what was
        // thrown away.
        if !state.accounts_unread
            || !self.account_ui.registry_ready
            || state.loading
            || !state.discarded.is_empty()
        {
            return None;
        }
        state.accounts_unread = false;
        let kept = self.kept_resume()?;
        let listing = self.list_conversations(kept.scope.clone());
        Some(Task::batch([listing, self.take_up_resume(kept)]))
    }
}
