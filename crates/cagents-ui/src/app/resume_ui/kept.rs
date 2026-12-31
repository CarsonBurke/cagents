//! The open picker, as the window's next process opens it again.

use super::*;

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeptResume {
    query: String,
    /// Compact persisted scope when the picker opened from a known directory:
    /// `(reach, directory)` instead of every worktree root.
    scope_at: Option<(Reach, PathBuf)>,
    /// Full scope fallback for older carried records or scopes without an
    /// origin directory.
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
    /// Whether the conversation that was highlighted in the window's last
    /// process may yet be listed.
    pub(super) fn awaits_returning(&self) -> bool {
        self.returning.is_some() && self.still_listing()
    }

    /// Whether more conversations, or more matches for the current search, may
    /// yet arrive for this opening.
    pub(super) fn still_listing(&self) -> bool {
        self.accounts_unread
            || self.indexing.is_some()
            || self.ask_agents_when_writable
            || !self.asking.is_empty()
            || (!self.query.trim().is_empty() && self.listening.searching())
    }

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

    fn hash_chosen(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let chosen = match self.selected {
            None => self
                .returning
                .as_ref()
                .map(|chosen| (chosen.card, chosen.conversation.as_deref())),
            Some(at) => self
                .row_at(at)
                .map(|row| (Some(row.card), row.conversation())),
        };
        chosen.hash(state);
    }
}

impl Cagents {
    /// The open picker, for the window's next process.
    pub(in crate::app) fn kept_resume(&self) -> Option<KeptResume> {
        let state = &self.resume_ui;
        if !state.open {
            return None;
        }
        // JSON names no other path.
        let (named, scope_at, scope) = match &state.scope {
            None => (true, None, None),
            Some(scope) => match &scope.origin {
                Some(origin) => (
                    origin.to_str().is_some(),
                    Some((scope.reach, origin.clone())),
                    None,
                ),
                None => {
                    let worktree = scope.worktree.iter();
                    let named = (scope.roots.iter())
                        .chain(
                            worktree
                                .flat_map(|worktree| worktree.roots.iter().chain(&worktree.nested)),
                        )
                        .all(|path| path.to_str().is_some());
                    (named, None, Some(scope.clone()))
                }
            },
        };
        named.then(|| KeptResume {
            query: state.query.clone(),
            scope_at,
            scope,
            chosen: state.chosen(),
            replace: state.replace,
            asked_from: state.asked_from,
        })
    }

    pub(in crate::app) fn hash_kept_resume(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let resume = &self.resume_ui;
        if !resume.open {
            false.hash(state);
            return;
        }
        match &resume.scope {
            Some(scope) => match &scope.origin {
                Some(origin) => {
                    if origin.to_str().is_none() {
                        false.hash(state);
                        return;
                    }
                    true.hash(state);
                    resume.query.hash(state);
                    1u8.hash(state);
                    scope.reach.hash(state);
                    origin.as_os_str().hash(state);
                }
                None => {
                    let worktree = scope.worktree.iter();
                    let named = (scope.roots.iter())
                        .chain(
                            worktree
                                .flat_map(|worktree| worktree.roots.iter().chain(&worktree.nested)),
                        )
                        .all(|path| path.to_str().is_some());
                    if !named {
                        false.hash(state);
                        return;
                    }
                    true.hash(state);
                    resume.query.hash(state);
                    2u8.hash(state);
                    scope.reach.hash(state);
                    scope.project.hash(state);
                    scope.roots.len().hash(state);
                    for path in &scope.roots {
                        path.as_os_str().hash(state);
                    }
                    match &scope.worktree {
                        None => false.hash(state),
                        Some(worktree) => {
                            true.hash(state);
                            worktree.label.hash(state);
                            worktree.roots.len().hash(state);
                            for path in &worktree.roots {
                                path.as_os_str().hash(state);
                            }
                            worktree.nested.len().hash(state);
                            for path in &worktree.nested {
                                path.as_os_str().hash(state);
                            }
                        }
                    }
                }
            },
            None => {
                true.hash(state);
                resume.query.hash(state);
                0u8.hash(state);
            }
        }
        resume.hash_chosen(state);
        resume.replace.hash(state);
        resume.asked_from.hash(state);
    }

    pub(in crate::app) fn reopen_resume(&mut self, kept: KeptResume) -> Task<Message> {
        if self.workspace_inputs_blocked() {
            return Task::none();
        }
        let scope = match &kept.scope_at {
            Some((reach, directory)) => {
                let mut scope = self.resume_scope(directory).unwrap_or_else(|| Scope {
                    reach: *reach,
                    project: folder_name(directory),
                    roots: vec![directory.clone()],
                    worktree: None,
                    origin: Some(directory.clone()),
                    places: Arc::default(),
                });
                scope.reach = *reach;
                Some(scope)
            }
            None => kept.scope.clone(),
        };
        match self.open_resume(scope) {
            Some(opened) => Task::batch([opened, self.take_up_resume(kept)]),
            None => Task::none(),
        }
    }

    /// Has the picker, which just began to list, show it as `kept` says.
    fn take_up_resume(&mut self, kept: KeptResume) -> Task<Message> {
        self.resume_ui.replace = kept.replace;
        self.resume_ui.asked_from = kept.asked_from;
        let queried = self.update_resume(Action::Query(kept.query));
        self.resume_ui.returning = kept
            .chosen
            .filter(|chosen| chosen.card.is_some() || chosen.conversation.is_some());
        queried
    }

    /// Stops waiting for the account registry once reading it has failed or
    /// ended without becoming ready, so a carried selection can fall back to
    /// the best match.
    pub(in crate::app) fn settle_resume_unread_accounts(&mut self) -> Option<Task<Message>> {
        if !self.resume_ui.accounts_unread || self.account_ui.registry_ready {
            return None;
        }
        self.resume_ui.accounts_unread = false;
        if !self.resume_ui.open {
            return None;
        }
        let selected = self.resume_ui.selection_to_keep();
        self.resume_rows_changed(selected)
            .then(|| self.reveal_resume_selection())
    }

    /// Lists again, once the window has read which accounts there are, for a
    /// picker opened before it had.
    pub(in crate::app) fn relist_resume(&mut self) -> Option<Task<Message>> {
        if !self.resume_ui.accounts_unread {
            return None;
        }
        if !self.account_ui.registry_ready {
            if self.account_ui.reading_registry() {
                return None;
            }
            return self.settle_resume_unread_accounts();
        }
        // Listing again would take what is being opened, and Undo for what was
        // thrown away.
        if self.resume_ui.loading || !self.resume_ui.discarded.is_empty() {
            return None;
        }
        self.resume_ui.accounts_unread = false;
        let scope = self.resume_ui.scope.clone();
        let kept = self.kept_resume()?;
        let listing = self.list_conversations(scope);
        Some(Task::batch([listing, self.take_up_resume(kept)]))
    }
}
