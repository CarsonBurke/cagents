//! Chat pull-request label synchronization and hold-expiry caching.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LabelSources {
    pub(super) board: u64,
    pub(super) worktrees: u64,
    pub(super) conversation: TerminalId,
    pub(super) watched: bool,
    /// The revision of what the chat's tool calls named.
    pub(super) tooled: u64,
    /// The revision of what was remembered of the conversation's list,
    /// which may come after the chat first labels its links.
    pub(super) remembered: u64,
}

impl Cagents {
    /// Keeps every chat's pull request labels current with what the window
    /// holds. Run after each update: unless the projects' pull requests, their
    /// repositories or the worktree rows changed, it compares a revision per
    /// project and a stamp per chat and does nothing else.
    pub(in crate::app) fn sync_pull_request_labels(&mut self) {
        use crate::ui_trace::{Phase, part};
        let board_part = part(Phase::Projection, "labels board refresh");
        let now = unix_ms();
        let pull_requests_lapse_at = self.hold_pull_requests(now);
        let projects_rev = crate::sidebar::SharedRevisioned::revision(&self.sidebar_model.projects);
        let listed_rev = self.refresh_ui.listed_revision();
        let github_rev = self.repository_load.github_availability.revision();
        let board_cached = self.refresh_ui.board_refresh_cache.is_some_and(
            |(cached_projects, cached_listed, cached_github, cached_at, cached_lapse)| {
                cached_projects == projects_rev
                    && cached_listed == listed_rev
                    && cached_github == github_rev
                    && now >= cached_at
                    && cached_lapse.is_none_or(|at| now < at)
            },
        );
        if !board_cached {
            let github = &self.repository_load.github_availability;
            let refresh = &self.refresh_ui;
            self.pull_request_board.refresh(
                &self.sidebar_model.projects,
                |project| {
                    github
                        .get(&project)
                        .and_then(GitHubAvailability::repository_key)
                },
                |project| refresh.listed_at(project),
                now,
            );
            self.refresh_ui.board_refresh_cache = Some((
                projects_rev,
                listed_rev,
                github_rev,
                now,
                self.pull_request_board.lapses_at(),
            ));
        }
        // Where each pull request is checked out, for the link cards; it
        // reads the sidebar again only when the projects changed.
        self.pull_request_board
            .observe_work(&self.sidebar_model.projects);
        let (board, worktrees) = (
            self.pull_request_board.generation(),
            self.worktree_paths.generation(),
        );
        // A conversation counts as watched once the shown inspector holds a
        // list taken since it last turned to it, not merely while it is shown:
        // until then what a chat took earlier may no longer be true.
        drop(board_part);
        let watched_part = part(Phase::Projection, "labels watched chats");
        let watched = self.listed_watched_conversations();
        drop(watched_part);
        let memory_rev = self.pull_request_memory.global_revision();
        let tooled_rev = pull_request_links::Tooled::global_revision();
        let inspected_rev = pull_request_links::Inspected::global_revision();
        let chat_runtime_rev = Runtime::global_label_revision();
        let cards_len = self.cards.len();
        let durable_ptr = Arc::as_ptr(&self.durable) as usize;
        if let Some(cached) = &self.refresh_ui.labels_cards_cache
            && cached.board == board
            && cached.worktrees == worktrees
            && cached.memory == memory_rev
            && cached.tooled == tooled_rev
            && cached.inspected == inspected_rev
            && cached.chat_runtime == chat_runtime_rev
            && cached.cards_len == cards_len
            && cached.durable_ptr == durable_ptr
            && cached.watched == watched
            && now >= cached.checked_at
            && cached.cards_lapse_at.is_none_or(|at| now < at)
        {
            self.refresh_ui.labels_lapse_at = cached
                .cards_lapse_at
                .into_iter()
                .chain(self.pull_request_board.lapses_at())
                .chain(pull_requests_lapse_at)
                .min();
            return;
        }
        #[cfg(test)]
        {
            self.refresh_ui.labels_card_scans += 1;
        }
        let stale_part = part(Phase::Projection, "labels stale chats");
        let memory = &self.pull_request_memory;
        let mut stale = Vec::new();
        let mut cards_lapse_at = None::<u64>;
        for (card, runtime) in &self.cards {
            let CardRuntime::Chat(runtime) = runtime else {
                continue;
            };
            let conversation = runtime.session.id;
            let built_from = LabelSources {
                board,
                worktrees,
                conversation,
                watched: watched.contains(&conversation),
                tooled: runtime.pull_request_tooled.revision(),
                remembered: memory.revision(conversation),
            };
            let inspected_lapse_at = runtime.pull_request_inspected.lapses_at();
            let lapsed = inspected_lapse_at.is_some_and(|at| at <= now);
            if lapsed || runtime.pull_request_labels_built_from != Some(built_from) {
                stale.push((*card, built_from));
            } else if let Some(at) = inspected_lapse_at {
                cards_lapse_at = Some(cards_lapse_at.map_or(at, |soonest| soonest.min(at)));
            }
        }
        drop(stale_part);
        let relabeled = !stale.is_empty();
        for (card, built_from) in stale {
            self.relabel_chat(card, built_from, now);
        }
        if relabeled {
            cards_lapse_at = self
                .cards
                .values()
                .filter_map(|runtime| match runtime {
                    CardRuntime::Chat(runtime) => runtime.pull_request_inspected.lapses_at(),
                    _ => None,
                })
                .min();
        }
        self.refresh_ui.labels_cards_cache = Some(crate::app::refresh_ui::LabelsCardsCache {
            board,
            worktrees,
            memory: self.pull_request_memory.global_revision(),
            tooled: pull_request_links::Tooled::global_revision(),
            inspected: pull_request_links::Inspected::global_revision(),
            chat_runtime: Runtime::global_label_revision(),
            cards_len: self.cards.len(),
            durable_ptr: Arc::as_ptr(&self.durable) as usize,
            watched,
            checked_at: now,
            cards_lapse_at,
        });
        self.refresh_ui.labels_lapse_at = cards_lapse_at
            .into_iter()
            .chain(self.pull_request_board.lapses_at())
            .chain(pull_requests_lapse_at)
            .min();
    }

    /// Stamps each project's pull requests, wherever the sidebar, Projects,
    /// Work and PR browser show them, with what the latest credential-scoped
    /// read of GitHub still vouches for at `now`, by the rule the chat's links
    /// follow, and returns when time alone next changes any of them. A project
    /// whose rows already carry their stamps is not borrowed mutably, so an
    /// update that changes no stamp leaves the projects' revision alone.
    pub(in crate::app) fn hold_pull_requests(&mut self, now: u64) -> Option<u64> {
        let projects_rev = crate::sidebar::SharedRevisioned::revision(&self.sidebar_model.projects);
        let listed_rev = self.refresh_ui.listed_revision();
        let review_requests_rev = self.refresh_ui.review_requests.revision();
        let lapse_at = if let Some((
            cached_projects,
            cached_listed,
            cached_reviews,
            cached_at,
            cached_lapse,
        )) = self.refresh_ui.projects_hold_cache
            && cached_projects == projects_rev
            && cached_listed == listed_rev
            && cached_reviews == review_requests_rev
            && now >= cached_at
            && cached_lapse.is_none_or(|at| now < at)
        {
            cached_lapse
        } else {
            let mut lapse_at = None::<u64>;
            let mut stale = Vec::new();
            for (index, project) in self.sidebar_model.projects.iter().enumerate() {
                let listed_at = self.refresh_ui.listed_at(project.id);
                let review_at = self.review_requests_confirmed_at(project.id);
                let (current, project_lapse) =
                    project.pull_requests_hold_plan(now, listed_at, review_at);
                if let Some(at) = project_lapse {
                    lapse_at = Some(lapse_at.map_or(at, |soonest| soonest.min(at)));
                }
                if !current {
                    stale.push((index, listed_at, review_at));
                }
            }
            // Only the projects whose holds changed are borrowed mutably, since
            // that marks the whole list revised. The views that copy the
            // projects' rows have already been projected for this update, so
            // they take them again.
            if !stale.is_empty() {
                let projects = &mut *self.sidebar_model.projects;
                for (index, listed_at, review_at) in stale {
                    projects[index].hold_pull_requests_at(now, listed_at, review_at);
                }
                // The same rows, so none goes with its menu open.
                drop(self.refresh_worktrees_pane());
                self.refresh_candidates_pane();
            }
            let updated_projects_rev =
                crate::sidebar::SharedRevisioned::revision(&self.sidebar_model.projects);
            self.refresh_ui.projects_hold_cache = Some((
                updated_projects_rev,
                listed_rev,
                review_requests_rev,
                now,
                lapse_at,
            ));
            lapse_at
        };
        let inspected_lapse_at = self.pull_request_inspector.hold_pull_requests(now);
        self.show_run_work();
        let browser_lapse_at = self
            .cards
            .values_mut()
            .filter_map(|runtime| match runtime {
                CardRuntime::PullRequests(pane) => pane.review.hold_pull_requests(now),
                _ => None,
            })
            .min();
        self.work_ui
            .hold_pull_requests(now)
            .into_iter()
            .chain(lapse_at)
            .chain(inspected_lapse_at)
            .chain(browser_lapse_at)
            .min()
    }

    /// Builds one chat's labels from the window's index and what the
    /// inspector listed for its conversation.
    pub(super) fn relabel_chat(&mut self, card: CardId, built_from: LabelSources, now: u64) {
        let _part =
            crate::ui_trace::part(crate::ui_trace::Phase::Projection, "labels relabel chat");
        // The project whose repository the chat works in, whatever channel it
        // is filed under: the sidebar's channel filing is not where it works.
        let project = self.card_state(card).and_then(|state| {
            let directory = self.unchanneled_card_worktree_indexed(state, &&self.worktree_paths)?;
            self.worktree_paths.project_of(directory)
        });
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return;
        };
        // What was listed for a conversation the chat has since left says
        // nothing of the one it is in.
        if runtime
            .pull_request_inspected
            .conversation()
            .is_some_and(|listed| listed != runtime.session.id)
        {
            runtime.pull_request_inspected = pull_request_links::Inspected::default();
        }
        // A list the inspector took before this runtime existed, or while it
        // was parked, is still the latest for its conversation; otherwise
        // what was listed for it last, before a restart perhaps.
        let conversation = runtime.session.id;
        if let Some(list) = pull_request_ui::labelling_list(
            self.pull_request_inspector.conversation_list(conversation),
            &runtime.pull_request_inspected,
            conversation,
            self.pull_request_memory.list(conversation, now),
        ) {
            runtime
                .pull_request_inspected
                .accept(conversation, &list, now);
        }
        runtime.pull_request_inspected.lapse(now);
        let worktree_paths = &self.worktree_paths;
        runtime
            .pull_request_tooled
            .locate(crate::ui_controls::home_folder(), |directory| {
                worktree_paths.project_of(directory)
            });
        let labels = self
            .pull_request_board
            .labels(
                project,
                &runtime.pull_request_inspected,
                &runtime.pull_request_tooled,
                built_from.watched,
            )
            .live_in(&runtime.pull_request_live);
        runtime.pull_request_labels_built_from = Some(built_from);
        runtime.set_pull_request_labels(Arc::new(labels));
    }

    /// Labels `conversation`'s chats from the list the inspector now holds for
    /// it, so they never watch the conversation themselves.
    pub(in crate::app) fn label_chat_pull_request_links(&mut self, conversation: TerminalId) {
        let Some(listed) = self
            .pull_request_inspector
            .conversation_list(conversation)
            .cloned()
        else {
            return;
        };
        let (board, worktrees) = (
            self.pull_request_board.generation(),
            self.worktree_paths.generation(),
        );
        let watched = self.inspector_watches(conversation);
        let now = unix_ms();
        let memory = &self.pull_request_memory;
        let remembered = memory.list(conversation, now);
        let changed = self
            .cards
            .iter_mut()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) if runtime.session.id == conversation => {
                    pull_request_ui::labelling_list(
                        Some(&listed),
                        &runtime.pull_request_inspected,
                        conversation,
                        remembered,
                    )
                    .filter(|list| {
                        runtime
                            .pull_request_inspected
                            .accept(conversation, list, now)
                    })
                    .map(|_| {
                        (
                            *card,
                            LabelSources {
                                board,
                                worktrees,
                                conversation,
                                watched,
                                tooled: runtime.pull_request_tooled.revision(),
                                remembered: memory.revision(conversation),
                            },
                        )
                    })
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        for (card, built_from) in changed {
            self.relabel_chat(card, built_from, now);
        }
        self.refresh_ui.labels_cards_cache = None;
    }
}
