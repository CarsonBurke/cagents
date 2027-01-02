use std::cell::{LazyCell, OnceCell};

use super::*;
use crate::model::{CardKind, TerminalId};

/// Where the window's channels and projects put its chats: what
/// [`SidebarState::chat_rows`] looks up for each, indexed once for a whole
/// refresh. Each index is built when a chat first needs it, so a refresh with
/// nothing to tell of builds none.
pub struct ChatPlaces<'a> {
    durable: &'a crate::model::WorkspaceState,
    projects: &'a [SidebarProject],
    conversations: OnceCell<Conversations>,
    roots: OnceCell<ListedRoots>,
    /// `(is_git, primary_worktree_id)` per project, indexed once per refresh so
    /// [`Self::is_linked`] avoids scanning `projects` for every chat.
    primary_worktrees: OnceCell<HashMap<ProjectId, (bool, Option<WorktreeId>)>>,
}

struct Conversations {
    /// The conversation of each open chat.
    chats: HashMap<CardId, TerminalId>,
    /// The project whose channels hold a conversation, through any open card
    /// of it. `None` where channels of two projects do.
    channels: HashMap<TerminalId, Option<ProjectId>>,
}

impl<'a> ChatPlaces<'a> {
    pub fn new(durable: &'a crate::model::WorkspaceState, projects: &'a [SidebarProject]) -> Self {
        Self {
            durable,
            projects,
            conversations: OnceCell::new(),
            roots: OnceCell::new(),
            primary_worktrees: OnceCell::new(),
        }
    }

    fn conversations(&self) -> &Conversations {
        self.conversations.get_or_init(|| {
            let mut chats = HashMap::new();
            let mut terminals = HashMap::new();
            for card in self.durable.cards.iter() {
                if !card.existence.is_open() {
                    continue;
                }
                match &card.kind {
                    CardKind::Chat(session) => {
                        chats.insert(card.id, session.id);
                    }
                    CardKind::Terminal(session) => {
                        terminals.insert(card.id, session.id);
                    }
                    _ => {}
                }
            }
            let mut channels = HashMap::new();
            for channel in &self.durable.channels {
                for card in &channel.cards {
                    let Some(conversation) = chats.get(card).or_else(|| terminals.get(card)) else {
                        continue;
                    };
                    let holder = channels
                        .entry(*conversation)
                        .or_insert(Some(channel.project_id));
                    if *holder != Some(channel.project_id) {
                        *holder = None;
                    }
                }
            }
            Conversations { chats, channels }
        })
    }

    /// Where the projects' checkouts are, from the attention fold's own
    /// reading of them if they are still the ones it read.
    fn roots<'b>(&'b self, attention: Option<&'b AttentionProjection>) -> &'b ListedRoots {
        attention
            .map(|projection| &projection.roots)
            .filter(|roots| roots.describe(self.projects))
            .unwrap_or_else(|| self.roots.get_or_init(|| ListedRoots::read(self.projects)))
    }

    /// Whether `worktree` is one of `project`'s linked worktrees, for which its
    /// Worktrees row speaks while folded.
    fn is_linked(&self, project: ProjectId, worktree: WorktreeId) -> bool {
        let primary = self.primary_worktrees.get_or_init(|| {
            let mut map = HashMap::with_capacity(self.projects.len());
            for entity in self.projects {
                map.entry(entity.id).or_insert_with(|| {
                    let is_git = entity.kind == ProjectKind::Git;
                    (
                        is_git,
                        is_git.then(|| primary_worktree_id(entity)).flatten(),
                    )
                });
            }
            map
        });
        primary
            .get(&project)
            .is_some_and(|&(is_git, primary)| is_git && primary != Some(worktree))
    }
}

/// How many worktrees' views are kept for going back to.
const PARKED_VIEWS: usize = 64;

impl SidebarState {
    /// Clears the count of attention rebuilds, so two states compare by
    /// what they hold rather than by how often they were rebuilt.
    #[cfg(any(test, feature = "test-support"))]
    pub fn forget_attention_rebuilds(&mut self) {
        self.attention_projection_rebuilds = 0;
    }

    /// The pane the Attention list draws as current.
    #[cfg(any(test, feature = "test-support"))]
    pub fn focused_card(&self) -> Option<CardId> {
        self.focused_card
    }

    pub fn reveal_worktree(
        &mut self,
        project: &SidebarProject,
        worktree: WorktreeId,
        navigation: bool,
    ) {
        let selection = Some(SidebarSelection::Worktree {
            project_id: project.id,
            worktree_id: worktree,
        });
        if navigation || self.nav.channel_selected || self.nav.selection != selection {
            let expand_group = project
                .worktrees
                .iter()
                .any(|row| row.id == worktree && !project.is_primary_worktree(&row.path))
                && !self.nav.expanded_worktree_groups.contains(&project.id);
            let uncollapse = self.nav.collapsed_projects.contains(&project.id);
            if uncollapse || expand_group {
                let nav = &mut *self.nav;
                if uncollapse {
                    nav.collapsed_projects.remove(&project.id);
                }
                if expand_group {
                    nav.expanded_worktree_groups.insert(project.id);
                }
            }
        }
    }

    pub fn set_channel_selected(&mut self, selected: bool) {
        if self.nav.channel_selected != selected {
            self.nav.channel_selected = selected;
        }
    }

    /// See [`Self::set_among_bots`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn among_bots(&self) -> bool {
        self.nav.among_bots
    }

    /// Whether the window is among the bots, whose own row says where it is.
    pub fn set_among_bots(&mut self, among_bots: bool) {
        if self.nav.among_bots != among_bots {
            self.nav.among_bots = among_bots;
        }
    }

    pub fn set_sidebar_worktrees(&mut self, mode: crate::settings::SidebarWorktrees) {
        if self.nav.sidebar_worktrees != mode {
            self.nav.sidebar_worktrees = mode;
        }
    }

    /// Withholds the sidebar's checkouts, or offers them again. The modes
    /// the settings hold are kept, and apply again once they are offered.
    pub fn withhold_checkouts(&mut self, withheld: bool) {
        if self.nav.checkouts_withheld != withheld {
            self.nav.checkouts_withheld = withheld;
        }
    }

    /// The default display and `project`'s own mode, for the project menu
    /// to offer the checkout choices from; none while checkouts are
    /// withheld.
    #[cfg(test)]
    pub(super) fn checkout_choices(
        &self,
        project: ProjectId,
    ) -> Option<(
        crate::settings::SidebarWorktrees,
        Option<crate::settings::SidebarWorktrees>,
    )> {
        self.nav.checkout_choices(project)
    }

    pub fn set_worktree_overrides(
        &mut self,
        overrides: BTreeMap<ProjectId, crate::settings::SidebarWorktrees>,
    ) {
        if self.nav.worktree_display_overrides != overrides {
            self.nav.worktree_display_overrides = overrides;
        }
    }

    /// How `project` shows its checkouts. Hiding them by default hides them
    /// in every project: the default is what the header's checkouts toggle
    /// flips, and a project's own mode applies again once they show.
    pub fn worktree_display(&self, project: ProjectId) -> crate::settings::SidebarWorktrees {
        self.nav.worktree_display(project)
    }

    /// Whether the list gives `project`'s open panes rows of their own in
    /// place of its checkouts: the unfiltered list, with its checkouts hidden.
    /// The Attention list names its panes in any case. A folder has no
    /// checkouts to hide: its header is its root.
    pub fn lists_panes(&self, project: &SidebarProject) -> bool {
        self.nav.lists_panes(project)
    }

    /// Whether any project's pane rows may be drawn, and so which of them
    /// is current matters to the list.
    pub(super) fn draws_pane_rows(&self) -> bool {
        self.nav.draws_pane_rows()
    }

    /// The checkouts whose rows the list draws, scrolled into view or not.
    /// The `compact` rail counts those it leaves out for having no news.
    pub fn drawn_worktrees<'a>(
        &self,
        project: &'a SidebarProject,
        compact: bool,
    ) -> Vec<&'a SidebarWorktree> {
        self.nav.drawn_worktrees(project, compact)
    }

    /// [`Self::drawn_worktrees`] in the order the list draws them, a search's
    /// best matches first. In the `compact` rail, those it leaves out follow
    /// the ones it draws.
    pub fn drawn_worktrees_in_order<'a>(
        &self,
        project: &'a SidebarProject,
        compact: bool,
    ) -> Vec<&'a SidebarWorktree> {
        let nav = &*self.nav;
        let query = project_filter_query(nav, compact);
        let mut drawn = if !query.is_empty() {
            let prepared = crate::search_match::PreparedQuery::new(&query);
            let whole = project.search_rank_prepared(&query, &prepared).is_some();
            nav.drawn_worktrees_ranked_sorted(project, &query, &prepared, whole)
                .0
        } else {
            nav.drawn_unfiltered_worktrees_in_display_order(project)
        };
        ordered_members(&mut drawn, project, nav, compact, |worktree| {
            SelectionRow::Worktree(project.id, worktree.id)
        });
        if compact {
            drawn.sort_by_cached_key(|worktree| {
                !compact_rail_shows_worktree(nav, project.id, worktree)
            });
        }
        drawn
    }

    /// Moves whenever which rows the list draws, or how, may have changed on
    /// this side of the model.
    pub fn list_revision(&self) -> u64 {
        SharedRevisioned::revision(&self.nav)
    }

    /// The checkout row marked as the one in use, if any.
    pub fn selected_checkout(&self) -> Option<(ProjectId, WorktreeId)> {
        self.nav.selected_checkout()
    }

    pub fn set_show_worktree_changes_icons(&mut self, show: bool) {
        if self.nav.hide_worktree_changes_icons != !show {
            self.nav.hide_worktree_changes_icons = !show;
        }
    }

    pub fn select_rows(
        &mut self,
        row: SelectionRow,
        intent: SelectionIntent,
        visible: &[SelectionRow],
    ) {
        self.nav.rows.select(row, intent, visible);
    }

    pub fn selected_rows(&self, visible: &[SelectionRow]) -> Vec<SelectionRow> {
        self.nav.rows.ordered(visible)
    }

    pub fn prune_row_selection(&mut self, visible: &[SelectionRow]) {
        if self.nav.rows.has_hidden(visible) {
            self.nav.rows.retain_visible(visible);
        }
    }

    pub fn clear_row_selection(&mut self) {
        if self.nav.rows != selection::Selection::default() {
            self.nav.rows.clear();
        }
    }
    pub fn has_row_selection(&self) -> bool {
        !self.nav.rows.is_empty()
    }
    /// Whether a search query narrows the list. Attention is not counted;
    /// its toggle stays in the header whether or not the search shows.
    pub fn has_search_query(&self) -> bool {
        self.nav.has_search_query()
    }

    /// Choosing a filter starts a fresh list, so rows kept only because they
    /// were dealt with under Attention go.
    pub(super) fn set_filter(&mut self, filter: SidebarFilter) {
        if self.nav.filter == filter
            && self.nav.retained_attention.is_empty()
            && !self.list_hovered
            && self.held_decision_bar.is_none()
        {
            return;
        }
        self.release_list_hold();
        if self.nav.filter != filter || !self.nav.retained_attention.is_empty() {
            let nav = &mut *self.nav;
            nav.retained_attention.clear();
            nav.filter = filter;
        }
    }

    /// Answers the list's [`crate::interaction::hover_region`]: the pointer
    /// coming over the list holds which rows it shows, and where, and its
    /// leaving lets the list settle.
    ///
    /// Only the Attention list and the compact rail choose their rows by what
    /// agents do. The whole list shows the same rows held or not, so it takes
    /// no [`ListHold`]: that would lay every row out again as the pointer
    /// arrives, and again as it leaves.
    pub fn hover_list(&mut self, model: &SidebarModel, compact: bool, over: bool) {
        if !over {
            self.release_list_hold();
        } else if !self.list_hovered && model.has_filtered_rows() {
            // A list still loading holds nothing worth keeping; the pointer's
            // next move over the loaded list takes the hold.
            self.list_hovered = true;
            self.held_decision_bar = Some(self.decisions.bar());
            if compact || self.nav.filter == SidebarFilter::Attention {
                let hold = ListHold::capture(model, self, compact);
                self.nav.list_hold.take(hold);
            }
        }
    }

    /// Grows the hold with the Working rows that arrived since it was
    /// taken, in the order they arrived, so each keeps its slot as later
    /// ones come and go. The application runs this at the tail of every
    /// update.
    pub fn follow_list(&mut self, model: &SidebarModel, compact: bool) {
        if !self.nav.list_hold.is_held() {
            return;
        }
        let rows: Vec<_> = self
            .held_progress_rows(model, compact)
            .map(InProgressRow::row)
            .collect();
        // What the rail drew since stays drawn as well.
        let rail: Vec<_> = if compact {
            ListHold::rail_rows(&model.projects, &self.nav).collect()
        } else {
            Vec::new()
        };
        if let Some(hold) = self.nav.list_hold.get()
            && rows.iter().all(|row| hold.in_progress.contains(row))
            && rail.iter().all(|row| hold.rail.contains(row))
        {
            return;
        }
        if let Some(hold) = self.nav.list_hold.get_mut() {
            hold.in_progress.extend(rows);
            hold.rail.extend(rail);
        }
    }

    /// Whether the pointer holds the list still.
    pub fn list_held(&self) -> bool {
        self.list_hovered
    }

    /// Lets the list settle without the pointer leaving it, as when it is
    /// hidden or replaced: a list no longer drawn hears no pointer leave.
    pub fn release_list_hold(&mut self) {
        self.held_decision_bar = None;
        self.release_rows();
    }

    /// Lets the rows settle. The pointer's next move over the list, if it is
    /// still there, holds them again as they are then.
    fn release_rows(&mut self) {
        self.list_hovered = false;
        if self.nav.list_hold.is_held() {
            self.nav.list_hold.release();
        }
    }

    /// Only the expanded section has visible child positions to hold.
    pub(super) fn held_progress_rows<'a>(
        &self,
        model: &'a SidebarModel,
        compact: bool,
    ) -> impl Iterator<Item = InProgressRow<'a>> {
        self.nav
            .in_progress_open
            .then(|| in_progress_rows(&model.projects, &model.other_folders, &self.nav, compact))
            .into_iter()
            .flatten()
    }

    pub fn saved_view(&self) -> SidebarView {
        SidebarView {
            // A hidden query is not applied, so there is nothing to restore.
            query: if self.nav.controls_expanded {
                self.nav.query.clone()
            } else {
                String::new()
            },
            controls_expanded: self.nav.controls_expanded,
            collapsed_projects: self.nav.collapsed_projects.clone(),
            expanded_worktree_groups: self.nav.expanded_worktree_groups.clone(),
            selection: self.nav.selection,
            expanded_directories: self.worktree_view.expanded_directories.clone(),
            collapsed_change_directories: self
                .worktree_view
                .collapsed_change_directories
                .iter()
                .map(|(scope, paths)| (*scope, paths.iter().cloned().collect()))
                .collect(),
            in_progress_open: self.nav.in_progress_open,
            filter: self.nav.filter,
            toggled_sections: self.worktree_view.toggled_sections.clone(),
            panel_open: self.panel_open,
            files_query: self.worktree_view.files_query.clone(),
            files_filter_open: self.worktree_view.files_filter_open,
            change_list_mode: self.change_list_mode,
            change_list_mode_chosen: Some(self.change_list_mode_chosen),
            changes_tab: if self.worktree_view.changes_tab_chosen {
                self.worktree_view.changes_tab
            } else {
                ChangesTab::default()
            },
            changes_tab_chosen: self.worktree_view.changes_tab_chosen,
        }
    }

    /// Hashes everything [`Self::saved_view`] is made of.
    pub fn hash_saved_view(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let nav = &*self.nav;
        nav.query.hash(state);
        nav.controls_expanded.hash(state);
        nav.collapsed_projects.hash(state);
        nav.expanded_worktree_groups.hash(state);
        nav.selection.hash(state);
        self.worktree_view.expanded_directories.hash(state);
        self.worktree_view.collapsed_change_directories.hash(state);
        nav.in_progress_open.hash(state);
        nav.filter.hash(state);
        self.worktree_view.toggled_sections.hash(state);
        self.panel_open.hash(state);
        self.worktree_view.files_query.hash(state);
        self.worktree_view.files_filter_open.hash(state);
        self.change_list_mode.hash(state);
        self.change_list_mode_chosen.hash(state);
        self.worktree_view.changes_tab.hash(state);
        self.worktree_view.changes_tab_chosen.hash(state);
    }

    /// How changed files are arranged: the user's choice, or flat until they
    /// make one. A flat list reads each file as its name with its folder
    /// beside it, which a short list of changes needs more than a tree.
    pub fn change_list_mode(&self) -> FileListMode {
        if self.change_list_mode_chosen {
            self.change_list_mode
        } else {
            FileListMode::Flat
        }
    }

    pub fn restore_view(&mut self, view: SidebarView) {
        {
            let nav = &mut *self.nav;
            // Views saved before hidden queries were dropped may still hold one.
            nav.query = if view.controls_expanded {
                view.query
            } else {
                String::new()
            };
            nav.controls_expanded = view.controls_expanded;
            nav.filter = view.filter;
            nav.collapsed_projects = view.collapsed_projects;
            nav.expanded_worktree_groups = view.expanded_worktree_groups;
            nav.selection = view.selection;
            nav.in_progress_open = view.in_progress_open;
        }
        self.worktree_view.toggled_sections = view.toggled_sections;
        self.panel_open = view.panel_open;
        self.worktree_view.files_query = view.files_query;
        self.worktree_view.files_filter_open = view.files_filter_open;
        self.change_list_mode = view.change_list_mode;
        // A view saved before the choice was recorded wrote tree, the old
        // default, whether or not anyone chose it; flat was always chosen.
        self.change_list_mode_chosen = view
            .change_list_mode_chosen
            .unwrap_or(view.change_list_mode == FileListMode::Flat);
        self.worktree_view.changes_tab = view.changes_tab;
        // A view saved before this was recorded kept any tab but Changes
        // only because someone chose it.
        self.worktree_view.changes_tab_chosen =
            view.changes_tab_chosen || view.changes_tab != ChangesTab::default();
        self.worktree_view.changes_tab_settled = self.worktree_view.changes_tab_chosen;
        self.worktree_view.expanded_directories = view.expanded_directories;
        self.worktree_view.collapsed_change_directories = view
            .collapsed_change_directories
            .into_iter()
            .map(|(scope, paths)| (scope, paths.into_iter().collect()))
            .collect();
        self.in_progress_fold_pending = false;
    }

    /// Folders the user opened, as display paths, for session persistence.
    pub fn expanded_display_paths(&self) -> Vec<String> {
        self.worktree_view
            .expanded_directories
            .iter()
            .map(|path| path.display().into_owned())
            .collect()
    }

    /// Restores folders opened in a previous session. Unknown or invalid
    /// paths are skipped: the tree still renders, just collapsed.
    pub fn restore_expanded_display_paths(&mut self, paths: &[String]) {
        use std::ffi::OsStr;
        self.worktree_view.expanded_directories = paths
            .iter()
            .filter_map(|path| crate::repository::RepoPath::parse(OsStr::new(path)).ok())
            .collect();
    }
    pub fn set_worktree_sort(&mut self, order: crate::settings::WorktreeSort) {
        if self.nav.worktree_sort != order {
            self.nav.worktree_sort = order;
        }
    }

    pub fn files_filter_open(&self) -> bool {
        self.worktree_view.files_filter_open
    }

    /// Unfolds `project`, leaving the search and filter as they are.
    pub fn expand_project(&mut self, project: ProjectId) {
        if self.nav.collapsed_projects.contains(&project) {
            self.nav.collapsed_projects.remove(&project);
        }
    }

    pub fn reveal_project(&mut self, project: ProjectId) {
        self.expand_project(project);
        self.show_every_row();
    }

    /// Drops the search and the filter, for a row they hide.
    pub fn show_every_row(&mut self) {
        if !self.nav.query.is_empty() {
            self.nav.query.clear();
        }
        self.set_filter(SidebarFilter::All);
    }

    /// Records unread attention without requiring a repository-owned pane.
    /// Ordinary terminal output and activity alone never call this.
    pub fn observe_card_update(&mut self, card: CardId) {
        if self.agent_updates.contains_key(&card) {
            return;
        }
        self.change_attention(card, |state| {
            state.agent_updates.entry(card).or_insert(None);
        });
    }

    pub fn observe_agent_update(&mut self, card: CardId, project: ProjectId, worktree: WorktreeId) {
        if self.agent_updates.get(&card) == Some(&Some((project, worktree))) {
            return;
        }
        self.change_attention(card, |state| {
            state.agent_updates.insert(card, Some((project, worktree)));
        });
    }

    /// The user has read `card`'s update. While the Attention filter is
    /// showing, the rows that update kept listed stay listed, dimmed, until
    /// the user hides read rows or changes the filter. Closing or removing a
    /// surface is not reading it; use [`Self::forget_card_attention`].
    pub fn acknowledge_agent_update(&mut self, card: CardId, placement: &AttentionPlacement<'_>) {
        if !self.agent_updates.contains_key(&card) && !self.update_concerns.contains_key(&card) {
            return;
        }
        let row = self.listed_attention_card(card);
        // News alone lists no row, so reading it leaves none behind.
        let listed = self.card_attention(card).needs_attention();
        let mut removed_unread = false;
        self.change_attention(card, |state| {
            removed_unread = state.agent_updates.remove(&card).is_some();
            state.update_concerns.remove(&card);
        });
        if removed_unread && listed && self.nav.filter == SidebarFilter::Attention {
            self.nav
                .retain_attention_rows(row, placement, Listing::Read);
        }
    }

    /// Call before recording that `card`'s agent, waiting for input, carries
    /// on. Its rows were listed for that wait, so, as with a read, the
    /// Attention filter keeps them listed, dimmed. The wait may have been
    /// answered here, elsewhere, or by a policy, so they are kept as handled
    /// rather than read. An agent that stops, disconnects or closes while
    /// waiting did not carry on and must not be settled.
    pub fn settle_waiting_agent(&mut self, card: CardId, placement: &AttentionPlacement<'_>) {
        if self
            .agent_activity
            .get(&card)
            .is_some_and(|entry| entry.activity.state.waits_on_user())
        {
            let row = self.listed_attention_card(card);
            if self.nav.filter == SidebarFilter::Attention {
                self.nav
                    .retain_attention_rows(row, placement, Listing::Handled);
            }
        }
    }

    /// Call before recording that `card`'s failure was dealt with: tried
    /// again, carried on, or marked as done, here or elsewhere. As with an
    /// answered wait, the Attention filter keeps its rows listed, dimmed.
    pub fn settle_failed_agent(&mut self, card: CardId, placement: &AttentionPlacement<'_>) {
        if self.failures.contains_key(&card) && self.nav.filter == SidebarFilter::Attention {
            let row = self.listed_attention_card(card);
            self.nav
                .retain_attention_rows(row, placement, Listing::Handled);
        }
    }

    /// Call before [`Self::set_project_bots`] and [`SidebarModel::set_bots`]
    /// with `bots`. Those that needed the person and no longer do were dealt
    /// with, here or elsewhere, so, as with a pane, the Attention filter keeps
    /// the rows `model` lists for them, dimmed.
    pub fn settle_project_bots(
        &mut self,
        model: &SidebarModel,
        bots: &[SidebarBot],
        compact: bool,
    ) {
        if self.nav.filter != SidebarFilter::Attention {
            return;
        }
        let mut handled: Vec<_> = self
            .nav
            .project_bots
            .values()
            .flatten()
            .filter(|bot| bot.needs_attention())
            .filter(|old| {
                bots.iter()
                    .any(|bot| bot.id == old.id && !bot.needs_attention())
            })
            .map(|bot| SelectionRow::Bot(bot.id))
            .collect();
        if handled.is_empty() {
            return;
        }
        let listed = visible_selection_rows(model, self, compact);
        handled.retain(|row| listed.contains(row));
        for row in handled {
            self.nav
                .retained_attention
                .entry(row)
                .or_insert(Listing::Handled);
        }
    }

    /// Drops kept rows whose channel, pane or bot no longer has one. A pane that
    /// closed, or joined a channel, is not listed again as though it had
    /// been read.
    pub fn prune_retained_attention(&mut self, model: &SidebarModel) {
        if self.nav.retained_attention.is_empty() {
            return;
        }
        // Projection can run on every terminal wake. Index live identities
        // once, rather than searching the entire model for every kept row.
        let live: HashSet<SelectionRow> = model
            .projects
            .iter()
            .flat_map(|project| {
                project
                    .channels
                    .iter()
                    .map(|channel| SelectionRow::Channel(channel.id))
                    .chain(project.panes.iter().map(|card| SelectionRow::Card(card.id)))
            })
            .chain(
                model
                    .other_folders
                    .iter()
                    .map(|card| SelectionRow::Card(card.id)),
            )
            .chain(
                model
                    .bots
                    .iter()
                    .filter(|bot| bot.project.is_some())
                    .map(|bot| SelectionRow::Bot(bot.id)),
            )
            .collect();
        if self
            .nav
            .retained_attention
            .keys()
            .any(|row| !live.contains(row))
        {
            self.nav
                .retained_attention
                .retain(|row, _| live.contains(row));
        }
    }

    /// How the Attention filter lists a channel row.
    #[cfg(test)]
    pub(super) fn channel_listing(&self, channel: &SidebarChannel) -> Listing {
        self.nav.channel_listing(channel)
    }

    /// How the Attention filter lists a pane row.
    #[cfg(test)]
    pub(super) fn card_listing(&self, card: &SidebarCard) -> Listing {
        self.nav.card_listing(card)
    }

    pub fn unread_updates(&self) -> &BTreeMap<CardId, Option<(ProjectId, WorktreeId)>> {
        &self.agent_updates
    }

    pub fn restore_unread_updates(
        &mut self,
        updates: BTreeMap<CardId, Option<(ProjectId, WorktreeId)>>,
    ) {
        let cards: BTreeSet<_> = self
            .agent_updates
            .keys()
            .chain(updates.keys())
            .copied()
            .collect();
        for card in cards {
            self.change_attention(card, |state| {
                if let Some(owner) = updates.get(&card) {
                    state.agent_updates.insert(card, *owner);
                } else {
                    state.agent_updates.remove(&card);
                    state.update_concerns.remove(&card);
                }
            });
        }
    }

    /// A removed surface is no longer an attention target. This is not a
    /// read acknowledgement: the Attention filter does not keep its rows
    /// listed, and no journal notice is acknowledged.
    pub fn forget_card_attention(&mut self, card: CardId) {
        if self.agent_updates.contains_key(&card)
            || self.update_concerns.contains_key(&card)
            || self.failures.contains_key(&card)
            || self.approval_requests.contains(&card)
            || self.page_dialogs.contains(&card)
            || self.usage_waits.contains(&card)
            || self.stopping.contains(&card)
            || self.agent_activity.contains_key(&card)
        {
            self.change_attention(card, |state| {
                state.agent_updates.remove(&card);
                state.update_concerns.remove(&card);
                state.failures.remove(&card);
                state.approval_requests.remove(&card);
                state.page_dialogs.remove(&card);
                state.usage_waits.remove(&card);
                state.stopping.remove(&card);
                state.agent_activity.remove(&card);
            });
        }
        self.card_backgrounds.remove(&card);
        if self.card_schedules.remove(&card).is_some() {
            self.resting_revision += 1;
        }
    }

    /// The caller has proved alias and canonical are the same conversation.
    /// Keep existing canonical attribution; otherwise await its current filing
    /// instead of carrying the alias's historical worktree into another view.
    pub fn transfer_card_update(&mut self, alias: CardId, canonical: CardId) {
        if alias != canonical && self.has_card_update(alias) {
            let concern = self.update_concerns.get(&alias).copied();
            self.change_attention(alias, |state| {
                state.agent_updates.remove(&alias);
                state.update_concerns.remove(&alias);
            });
            self.change_attention(canonical, |state| {
                state.agent_updates.entry(canonical).or_insert(None);
                if let Some(concern) = concern {
                    let kept = state.update_concerns.entry(canonical).or_insert(concern);
                    *kept = (*kept).max(concern);
                }
            });
        }
    }

    pub fn has_card_update(&self, card: CardId) -> bool {
        self.agent_updates.contains_key(&card)
    }

    pub fn has_agent_update(&self, project: ProjectId, worktree: WorktreeId) -> bool {
        self.nav.has_agent_update(project, worktree)
    }

    /// Replaces the worktrees that hold an open pane.
    pub fn set_worktrees_with_panes(&mut self, worktrees: BTreeSet<(ProjectId, WorktreeId)>) {
        if self.nav.worktrees_with_panes != worktrees {
            self.nav.worktrees_with_panes = worktrees;
        }
    }

    /// Replaces the projects that can't be read and have panes open.
    pub fn set_unreadable_with_panes(&mut self, projects: BTreeSet<ProjectId>) {
        if self.nav.unreadable_with_panes != projects {
            self.nav.unreadable_with_panes = projects;
        }
    }

    /// Replace where open panes are filed. A change rebuilds the pane rows
    /// at the next projection; an unchanged map costs one comparison.
    pub fn set_pane_checkouts(&mut self, checkouts: BTreeMap<CardId, (ProjectId, WorktreeId)>) {
        if self.pane_checkouts == checkouts {
            return;
        }
        self.pane_checkouts = checkouts;
        self.mark_attention_projection_dirty();
    }

    pub fn worktree_has_panes(&self, project: ProjectId, worktree: WorktreeId) -> bool {
        self.nav.worktree_has_panes(project, worktree)
    }

    /// Existing attention owners, for rebinding after workspace topology changes.
    /// Ordinary grid output does not need to rediscover these owners.
    pub fn attention_cards(&self) -> impl Iterator<Item = CardId> + '_ {
        self.agent_activity
            .keys()
            .chain(self.agent_updates.keys())
            .copied()
    }

    /// Move cached activity and unread attention without synthesizing a new turn.
    pub fn reattribute_card_attention(
        &mut self,
        card: CardId,
        owner: Option<(ProjectId, WorktreeId)>,
    ) {
        let activity_changes = self
            .agent_activity
            .get(&card)
            .is_some_and(|entry| entry.owner != owner);
        let update_changes = self
            .agent_updates
            .get(&card)
            .is_some_and(|unread| *unread != owner);
        if !activity_changes && !update_changes {
            return;
        }
        self.change_attention(card, |state| {
            if let Some(activity) = state.agent_activity.get_mut(&card) {
                activity.owner = owner;
            }
            if let Some(unread) = state.agent_updates.get_mut(&card) {
                *unread = owner;
            }
        });
    }

    pub fn card_activity(&self, card: CardId) -> Option<crate::agent::Activity> {
        self.agent_activity.get(&card).map(|entry| entry.activity)
    }

    pub fn clear_agent_activity(&mut self, card: CardId) {
        if !self.agent_activity.contains_key(&card) {
            return;
        }
        self.change_attention(card, |state| {
            state.agent_activity.remove(&card);
        });
    }

    pub fn set_card_activity(&mut self, card: CardId, activity: crate::agent::Activity) {
        let limited = self
            .agent_activity
            .get(&card)
            .is_some_and(|entry| entry.limited);
        let next = PaneActivity {
            owner: None,
            activity,
            limited,
        };
        if self.agent_activity.get(&card) == Some(&next)
            && self
                .agent_updates
                .get(&card)
                .is_none_or(|owner| owner.is_none())
        {
            return;
        }
        self.change_attention(card, |state| {
            state.agent_activity.insert(card, next);
            if let Some(owner) = state.agent_updates.get_mut(&card) {
                *owner = None;
            }
        });
    }

    pub fn set_agent_activity(
        &mut self,
        card: CardId,
        project: ProjectId,
        worktree: WorktreeId,
        activity: crate::agent::Activity,
    ) {
        let owner = Some((project, worktree));
        let limited = self
            .agent_activity
            .get(&card)
            .is_some_and(|entry| entry.limited);
        let next = PaneActivity {
            owner,
            activity,
            limited,
        };
        if self.agent_activity.get(&card) == Some(&next)
            && self
                .agent_updates
                .get(&card)
                .is_none_or(|attribution| *attribution == owner)
        {
            return;
        }
        self.change_attention(card, |state| {
            state.agent_activity.insert(card, next);
            if let Some(attribution) = state.agent_updates.get_mut(&card) {
                *attribution = owner;
            }
        });
    }

    pub fn agent_activity(
        &self,
        project: ProjectId,
        worktree: WorktreeId,
    ) -> Option<crate::agent::ActivityState> {
        self.nav.agent_activity(project, worktree)
    }

    /// What the sidebar knows of `card`'s agent. Whether it is starting, has
    /// ended or is out of reach is the window's to add.
    pub fn card_evidence(&self, card: CardId) -> Evidence {
        let entry = self.agent_activity.get(&card);
        let activity = entry.map(|entry| entry.activity.state);
        // An unread update that tells of a failure is one until it is read.
        let failed_update = || {
            (self.has_card_update(card)
                && self.update_concerns.get(&card) == Some(&UpdateConcern::Failed))
            .then_some(Failure::Failed)
        };
        Evidence {
            activity,
            requesting: self.approval_requests.contains(&card),
            failure: self.failures.get(&card).copied().or_else(failed_update),
            // One at work has gone on already.
            limited: entry.is_some_and(|entry| entry.limited)
                || self.usage_waits.contains(&card)
                    && activity != Some(crate::agent::ActivityState::Working),
            stopping: self.stopping.contains(&card),
            ..Evidence::default()
        }
    }

    pub fn card_attention(&self, card: CardId) -> AttentionSummary {
        AttentionSummary::of(
            self.card_evidence(card),
            self.has_card_update(card),
            self.update_concerns.get(&card).copied(),
        )
        .waiting_for_usage(self.usage_waits.contains(&card))
        .page_asking(self.page_dialogs.contains(&card))
    }

    /// Every card that currently holds any attention input. Cards absent from
    /// this iterator are guaranteed to have [`AttentionSummary::default`].
    /// May yield the same [`CardId`] more than once.
    pub fn attention_input_cards(&self) -> impl Iterator<Item = CardId> + '_ {
        self.agent_activity
            .keys()
            .chain(self.agent_updates.keys())
            .chain(self.failures.keys())
            .chain(self.approval_requests.iter())
            .chain(self.usage_waits.iter())
            .chain(self.stopping.iter())
            .chain(self.page_dialogs.iter())
            .copied()
    }

    pub(super) fn attention_owner(&self, card: CardId) -> Option<(ProjectId, WorktreeId)> {
        self.agent_activity
            .get(&card)
            .and_then(|entry| entry.owner)
            .or_else(|| self.agent_updates.get(&card).copied().flatten())
    }

    /// Where `card`'s attention shows when no channel holds it and it
    /// records no checkout of its own. An agent that has reported nothing
    /// here, as one whose chat failed before this window opened, is where the
    /// workspace files its pane.
    fn attention_place(&self, card: CardId) -> Option<(ProjectId, WorktreeId)> {
        self.attention_owner(card)
            .or_else(|| self.pane_checkouts.get(&card).copied())
    }

    /// Replaces the chats whose last run went wrong and was not dealt with
    /// since, by their panes. Reading one changes nothing here. Returns
    /// whether any card's attention changed.
    pub fn set_failures(&mut self, failures: BTreeMap<CardId, Failure>) -> bool {
        if self.failures == failures {
            return false;
        }
        let changed: BTreeSet<_> = self
            .failures
            .keys()
            .chain(failures.keys())
            .copied()
            .filter(|card| self.failures.get(card) != failures.get(card))
            .collect();
        for card in changed {
            self.change_attention(card, |state| match failures.get(&card) {
                Some(&failure) => {
                    state.failures.insert(card, failure);
                }
                None => {
                    state.failures.remove(&card);
                }
            });
        }
        true
    }

    /// Whether `card`'s chat went wrong and was not dealt with since.
    pub fn has_failed(&self, card: CardId) -> bool {
        self.failures.contains_key(&card)
    }

    /// The panes of the chats [`Self::set_failures`] was last given.
    pub fn failed_cards(&self) -> impl Iterator<Item = CardId> + '_ {
        self.failures.keys().copied()
    }

    /// Replaces the cards whose agent waits on the user to review a request
    /// outside its provider's prompts, such as scheduled work. Returns
    /// whether any card's attention changed.
    pub fn set_approval_requests(&mut self, cards: BTreeSet<CardId>) -> bool {
        let changed: Vec<_> = self
            .approval_requests
            .symmetric_difference(&cards)
            .copied()
            .collect();
        for card in &changed {
            let card = *card;
            self.change_attention(card, |state| {
                if cards.contains(&card) {
                    state.approval_requests.insert(card);
                } else {
                    state.approval_requests.remove(&card);
                }
            });
        }
        !changed.is_empty()
    }

    /// Replaces the browser panes out of view whose page waits for the user to
    /// answer it. Returns whether any card's attention changed.
    pub fn set_page_dialogs(&mut self, cards: BTreeSet<CardId>) -> bool {
        let changed: Vec<_> = self
            .page_dialogs
            .symmetric_difference(&cards)
            .copied()
            .collect();
        for card in &changed {
            let card = *card;
            self.change_attention(card, |state| {
                if cards.contains(&card) {
                    state.page_dialogs.insert(card);
                } else {
                    state.page_dialogs.remove(&card);
                }
            });
        }
        !changed.is_empty()
    }

    /// The requests of `project` that wait for the user's approval with no
    /// open pane to show them.
    pub fn project_requests(&self, project: ProjectId) -> &[ProjectRequest] {
        self.nav.project_requests(project)
    }

    /// Replaces the requests of each project that wait for the user's approval
    /// with no open pane to show them. Returns whether any changed.
    pub fn set_project_requests(
        &mut self,
        requests: BTreeMap<ProjectId, Vec<ProjectRequest>>,
    ) -> bool {
        if self.nav.project_requests == requests {
            return false;
        }
        self.nav.project_requests = requests;
        true
    }

    /// Lists each of `bots` that has a project under it, in the order given.
    pub fn set_project_bots(&mut self, bots: &[SidebarBot]) {
        let mut placed = BTreeMap::<_, Vec<_>>::new();
        for bot in bots {
            if let Some(project) = bot.project {
                placed.entry(project).or_default().push(bot.clone());
            }
        }
        if *self.nav.project_bots != placed {
            self.nav.project_bots = Arc::new(placed);
        }
    }

    /// Replaces the cards whose agent goes on by itself once its account has
    /// usage again. Returns whether any card's attention changed.
    pub fn set_usage_waits(&mut self, cards: BTreeSet<CardId>) -> bool {
        let changed: Vec<_> = self
            .usage_waits
            .symmetric_difference(&cards)
            .copied()
            .collect();
        for card in &changed {
            let card = *card;
            self.change_attention(card, |state| {
                if cards.contains(&card) {
                    state.usage_waits.insert(card);
                } else {
                    state.usage_waits.remove(&card);
                }
            });
        }
        !changed.is_empty()
    }

    /// Whether any card currently has recorded failure state.
    pub fn has_any_failures(&self) -> bool {
        !self.failures.is_empty()
    }

    /// Whether any card currently waits for usage.
    pub fn has_any_usage_waits(&self) -> bool {
        !self.usage_waits.is_empty()
    }

    /// Whether any card currently has a recorded schedule.
    pub fn has_any_schedules(&self) -> bool {
        !self.card_schedules.is_empty()
    }

    /// Whether any card or projected row currently has recorded background work.
    pub fn has_any_backgrounds(&self) -> bool {
        !self.card_backgrounds.is_empty() || !self.nav.row_backgrounds.is_empty()
    }

    /// Whether any attention rows are retained in the Attention filter.
    pub fn has_any_retained_attention(&self) -> bool {
        !self.nav.retained_attention.is_empty()
    }

    /// The listed project a loose (non-channeled) chat card currently files
    /// under, matching [`Self::chat_rows`] placement rules using the cached
    /// [`ListedRoots`] from the attention projection when available.
    pub fn loose_chat_project(
        &self,
        card: CardId,
        durable: &crate::model::WorkspaceState,
        projects: &[SidebarProject],
    ) -> Option<ProjectId> {
        let cached = self
            .attention_projection
            .as_ref()
            .map(|projection| &projection.roots)
            .filter(|roots| roots.describe(projects));
        let owned;
        let roots = match cached {
            Some(roots) => roots,
            None => {
                owned = ListedRoots::read(projects);
                &owned
            }
        };
        let filed = || self.pane_checkouts.get(&card).copied();
        let placed = match durable.card_scopes.get(&card) {
            Some(scope) => roots.at(scope).unwrap_or_else(filed),
            None => self.attention_owner(card).or_else(filed),
        }
        .filter(|checkout| roots.has(*checkout));
        placed.map(|(project, _)| project)
    }

    /// Replaces the cards whose agent was asked to stop the turn it works on.
    pub fn set_stopping(&mut self, cards: BTreeSet<CardId>) {
        let changed: Vec<_> = self
            .stopping
            .symmetric_difference(&cards)
            .copied()
            .collect();
        for card in changed {
            self.change_attention(card, |state| {
                if cards.contains(&card) {
                    state.stopping.insert(card);
                } else {
                    state.stopping.remove(&card);
                }
            });
        }
    }

    /// Updates whether `card`'s agent was asked to stop without scanning other
    /// cards.
    pub fn set_card_stopping(&mut self, card: CardId, stopping: bool) {
        if self.stopping.contains(&card) == stopping {
            return;
        }
        self.change_attention(card, |state| {
            if stopping {
                state.stopping.insert(card);
            } else {
                state.stopping.remove(&card);
            }
        });
    }

    /// Whether a usage limit stops `card`'s agent. A pane reporting no
    /// activity has no agent for a limit to stop.
    pub fn set_card_limited(&mut self, card: CardId, limited: bool) {
        if self
            .agent_activity
            .get(&card)
            .is_none_or(|entry| entry.limited == limited)
        {
            return;
        }
        self.change_attention(card, |state| {
            if let Some(entry) = state.agent_activity.get_mut(&card) {
                entry.limited = limited;
            }
        });
    }

    /// Replaces what `card`'s provider will run by itself, as its outline.
    /// It is no attention: it changes no count, and a row reads it with
    /// [`Self::card_schedule`]. It is kept apart from the pane's activity,
    /// which reports replace or clear while the schedule still holds.
    /// Returns whether it changed.
    pub fn set_card_schedule(&mut self, card: CardId, schedule: crate::chat::Schedule) -> bool {
        let changed = if schedule.is_empty() {
            self.card_schedules.remove(&card).is_some()
        } else if self.card_schedules.get(&card) == Some(&schedule) {
            false
        } else {
            self.card_schedules.insert(card, schedule);
            true
        };
        self.resting_revision += u64::from(changed);
        changed
    }

    /// Replaces what `card`'s agent left going while it does nothing itself.
    /// It comes with the pane's activity and is set just before it, so a row
    /// that reads [`Self::card_background`] sees both or neither.
    pub fn set_card_background(
        &mut self,
        card: CardId,
        background: Option<crate::agent::background::Background>,
    ) {
        if self.card_backgrounds.get(&card) == background.as_ref() {
            return;
        }
        match background {
            Some(background) => self.card_backgrounds.insert(card, background),
            None => self.card_backgrounds.remove(&card),
        };
        self.resting_revision += 1;
    }

    /// What `card`'s agent left running, and its state, if that is all that
    /// goes on: an agent at work or waiting on the user shows that instead.
    pub fn card_background(
        &self,
        card: CardId,
    ) -> Option<(
        crate::agent::ActivityState,
        &crate::agent::background::Background,
    )> {
        let state = self.agent_activity.get(&card)?.activity.state;
        state
            .runs_in_background()
            .then(|| self.card_backgrounds.get(&card))
            .flatten()
            .map(|background| (state, background))
    }

    /// What the resting chats each row outside the channels speaks for left
    /// running; see [`Self::chat_rows`].
    pub fn background_rows(
        &self,
        places: &ChatPlaces<'_>,
    ) -> BTreeMap<
        ChatRow,
        Vec<(
            crate::agent::ActivityState,
            &crate::agent::background::Background,
        )>,
    > {
        self.chat_rows(
            places,
            self.card_backgrounds
                .keys()
                .filter_map(|&card| Some((card, self.card_background(card)?))),
        )
    }

    /// Changes each time any pane's schedule, or what its agent left
    /// running, does.
    pub fn resting_revision(&self) -> u64 {
        self.resting_revision
    }

    /// What `card`'s resting agent will run by itself, if anything: an agent at
    /// work or waiting on the user shows that instead, and one whose
    /// provider has gone runs nothing.
    pub fn card_schedule(&self, card: CardId) -> Option<&crate::chat::Schedule> {
        self.agent_activity
            .get(&card)
            .is_some_and(|entry| entry.activity.state.at_rest())
            .then(|| self.card_schedules.get(&card))
            .flatten()
    }

    /// The schedules of the idle chats each row outside the channels speaks
    /// for; see [`Self::chat_rows`].
    pub fn scheduled_rows(
        &self,
        places: &ChatPlaces<'_>,
    ) -> BTreeMap<ChatRow, Vec<&crate::chat::Schedule>> {
        self.chat_rows(
            places,
            self.card_schedules
                .keys()
                .filter_map(|&card| Some((card, self.card_schedule(card)?))),
        )
    }

    /// What is told of `chats` by each row outside the channels that speaks
    /// for them: a chat's worktree or checkout row, the folded Worktrees row
    /// over a linked worktree's, its pane's own row, and its project's
    /// header, which also speaks for its channels' chats. A chat is placed
    /// where its activity shows: its recorded checkout, or else the one its
    /// agent reported from, or else the one the workspace files its pane
    /// under.
    pub fn chat_rows<T: Copy>(
        &self,
        places: &ChatPlaces<'_>,
        chats: impl IntoIterator<Item = (CardId, T)>,
    ) -> BTreeMap<ChatRow, Vec<T>> {
        let mut rows = BTreeMap::<_, Vec<_>>::new();
        let roots = LazyCell::new(|| places.roots(self.attention_projection.as_ref()));
        for (card, told) in chats {
            let conversations = places.conversations();
            // Only a chat is told of here, so a card since handed to a
            // terminal is stale.
            let Some(conversation) = conversations.chats.get(&card) else {
                continue;
            };
            // As the attention fold counts a conversation once, a chat whose
            // conversation any channel holds, through this card or another,
            // shows on that channel's row, which words its own; no worktree
            // row shows it. Channels of two projects place it
            // nowhere, as the fold refuses to.
            if let Some(holder) = conversations.channels.get(conversation) {
                if let Some(project) = holder {
                    rows.entry(ChatRow::Project(*project))
                        .or_default()
                        .push(told);
                }
                continue;
            }
            let filed = || self.pane_checkouts.get(&card).copied();
            // A path that is no row's own is where the workspace files it, as
            // in the attention fold.
            let placed = match places.durable.card_scopes.get(&card) {
                Some(scope) => roots.at(scope).unwrap_or_else(filed),
                None => self.attention_owner(card).or_else(filed),
            }
            .filter(|checkout| roots.has(*checkout));
            // A pane outside every listed project has its own row, and no
            // other speaks for it.
            if let Some(row) = self.attention_card_row(card) {
                rows.entry(ChatRow::Card(row)).or_default().push(told);
            };
            // A Folder's root has no row; its header shows the root's chats
            // as it shows their activity.
            let Some((project, worktree)) = placed else {
                continue;
            };
            rows.entry(ChatRow::Worktree(project, worktree))
                .or_default()
                .push(told);
            if places.is_linked(project, worktree) {
                rows.entry(ChatRow::Worktrees(project))
                    .or_default()
                    .push(told);
            }
            rows.entry(ChatRow::Project(project))
                .or_default()
                .push(told);
        }
        rows
    }

    /// Replaces what each row says of its scheduled chats, worded from
    /// [`Self::scheduled_rows`]. Returns whether any row's changed.
    pub fn set_row_schedules(&mut self, schedules: BTreeMap<ChatRow, Arc<str>>) -> bool {
        if self.nav.row_schedules == schedules {
            return false;
        }
        self.nav.row_schedules = schedules;
        true
    }

    /// Updates a single row's schedule entry without rebuilding the map or
    /// bumping `nav`'s revision when unchanged.
    pub fn set_row_schedule_entry(&mut self, row: ChatRow, schedule: Option<Arc<str>>) {
        if self.nav.row_schedules.get(&row) == schedule.as_ref() {
            return;
        }
        match schedule {
            Some(headline) => {
                self.nav.row_schedules.insert(row, headline);
            }
            None => {
                self.nav.row_schedules.remove(&row);
            }
        }
    }

    /// Replaces what each row outside the channels says its chats left
    /// unfinished, from [`Self::chat_rows`].
    pub fn set_row_unfinished(&mut self, unfinished: BTreeMap<ChatRow, Unfinished>) {
        if self.nav.row_unfinished != unfinished {
            self.nav.row_unfinished = unfinished;
        }
    }

    /// Updates a single row's unfinished entry without rebuilding the map or
    /// bumping `nav`'s revision when unchanged.
    pub fn set_row_unfinished_entry(&mut self, row: ChatRow, unfinished: Option<Unfinished>) {
        if self.nav.row_unfinished.get(&row) == unfinished.as_ref() {
            return;
        }
        match unfinished {
            Some(value) => {
                self.nav.row_unfinished.insert(row, value);
            }
            None => {
                self.nav.row_unfinished.remove(&row);
            }
        }
    }

    /// Replaces what each row outside the channels says its resting chats
    /// left running, worded from [`Self::background_rows`].
    pub fn set_row_backgrounds(&mut self, backgrounds: BTreeMap<ChatRow, Arc<str>>) {
        if self.nav.row_backgrounds != backgrounds {
            self.nav.row_backgrounds = backgrounds;
        }
    }

    /// Replaces when the chats of each row outside the channels were last at
    /// work, from [`Self::chat_rows`].
    pub fn set_row_last_active(&mut self, last_active: BTreeMap<ChatRow, u64>) {
        if self.nav.row_last_active != last_active {
            self.nav.row_last_active = last_active;
        }
    }

    /// Updates a single row's last-active timestamp without rebuilding the map
    /// or bumping `nav`'s revision when unchanged.
    pub fn set_row_last_active_entry(&mut self, row: ChatRow, last_active: Option<u64>) {
        if self.nav.row_last_active.get(&row).copied() == last_active {
            return;
        }
        match last_active {
            Some(at) => {
                self.nav.row_last_active.insert(row, at);
            }
            None => {
                self.nav.row_last_active.remove(&row);
            }
        }
    }

    /// When `row`'s chats were last at work, once none is.
    pub fn row_last_active(&self, row: ChatRow) -> Option<u64> {
        self.nav.row_last_active(row)
    }

    /// What `row`'s resting chats left running, if anything, as its tooltip
    /// says it.
    pub fn row_background(&self, row: ChatRow) -> Option<&str> {
        self.nav.row_background(row)
    }

    /// What `row`'s stopped chats left unfinished, if anything.
    pub fn row_unfinished(&self, row: ChatRow) -> Option<&Unfinished> {
        self.nav.row_unfinished(row)
    }

    /// What `row`'s idle chats will run by themselves, if anything, as its
    /// tooltip names it after "Scheduled: ".
    pub fn row_schedule(&self, row: ChatRow) -> Option<&str> {
        self.nav.row_schedule(row)
    }

    /// Replaces what explicit unacknowledged journal news says about how
    /// each card's runs ended: Failed, or ended without an outcome. This
    /// never changes live activity, and never treats cancellation or an
    /// unknown outcome as failure.
    /// Sets how many automations need a look, which Automations counts; see
    /// [`Self::automation_attention`]. Whether it changed.
    pub fn set_automation_attention(&mut self, count: usize) -> bool {
        std::mem::replace(&mut self.automation_attention, count) != count
    }

    pub fn automation_attention(&self) -> usize {
        self.automation_attention
    }

    /// Sets how many distinct current-host conversations await a decision.
    /// Returns whether the summary changed.
    pub fn set_decisions(&mut self, summary: DecisionSummary) -> bool {
        std::mem::replace(&mut self.decisions, summary) != summary
    }

    pub fn decisions(&self) -> DecisionSummary {
        self.decisions
    }

    /// What the strip above the list lays out: what is there to act on now,
    /// or, while the pointer is over the list, what was when it came. The
    /// strip coming, going or changing height would move the row about to be
    /// pressed.
    pub(super) fn decision_bar(&self) -> HeldDecisionBar {
        self.held_decision_bar
            .unwrap_or_else(|| self.decisions.bar())
    }

    /// How many chats need something the strip does not show, because the
    /// pointer over the list keeps it from appearing. The header's attention
    /// control counts them meanwhile.
    pub(super) fn decisions_held_back(&self) -> usize {
        let bar = self.decision_bar();
        let decisions = if bar.decisions {
            0
        } else {
            self.decisions.pending + self.decisions.needs_refresh
        };
        decisions + if bar.failed { 0 } else { self.decisions.failed }
    }

    pub fn set_update_concerns(&mut self, concerns: BTreeMap<CardId, UpdateConcern>) -> bool {
        let changed: Vec<_> = self
            .update_concerns
            .keys()
            .chain(concerns.keys())
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|card| self.update_concerns.get(card) != concerns.get(card))
            .collect();
        let did_change = !changed.is_empty();
        for card in changed {
            self.change_attention(card, |state| match concerns.get(&card) {
                Some(concern) => {
                    state.update_concerns.insert(card, *concern);
                }
                None => {
                    state.update_concerns.remove(&card);
                }
            });
        }
        did_change
    }

    // The projection describes the rows the user saw. Preserve its rows
    // through a batch of reads even while the summary counters are changing.
    pub(super) fn listed_attention_card(&self, card: CardId) -> Option<CardId> {
        match &self.attention_projection {
            Some(projection) => projection.card_rows.get(&card).copied(),
            None => Some(card),
        }
    }

    /// The panes the last attention projection gave rows of their own.
    pub(super) fn projected_cards(&self) -> &[ProjectedCard] {
        self.attention_projection
            .as_ref()
            .map_or(&[], |projection| projection.cards.as_slice())
    }

    /// The pane row `card`'s attention shows on, if the last projection gave
    /// its conversation one.
    pub fn attention_card_row(&self, card: CardId) -> Option<CardId> {
        self.attention_projection
            .as_ref()?
            .card_rows
            .get(&card)
            .copied()
    }

    /// Notes whether the window shows its workspace of slots. Cheap and
    /// idempotent, as [`Self::follow_card`] is.
    pub fn show_workspace_slots(&mut self, shown: bool) {
        if self.nav.workspace_slots != shown {
            self.nav.workspace_slots = shown;
        }
    }

    /// Notes the channels some of whose chats go on without a tab, whose
    /// menus offer to reopen them. Cheap and idempotent, as
    /// [`Self::follow_card`] is.
    pub fn show_closed_tabs(&mut self, channels: BTreeSet<ChannelId>) {
        if self.nav.closed_tabs != channels {
            self.nav.closed_tabs = channels;
        }
    }

    /// Whether the menu of `channel`'s row offers to reopen closed tabs.
    pub fn offers_closed_tabs(&self, channel: ChannelId) -> bool {
        self.nav.channel_offers(channel).closed_tabs
    }

    /// The pane whose row a right click or the Menu key was on. Its menu is its
    /// tab's, which the application builds, so the list only says whose.
    pub fn pane_menu(&self) -> crate::interaction::MenuSubject<CardId> {
        self.nav.pane_menu.clone()
    }

    /// Whether `row` can be opened in a new slot now: a channel or pane,
    /// each of which names the pane the slot would show, while the
    /// workspace shows.
    pub fn opens_in_new_slot(&self, row: SelectionRow) -> bool {
        self.nav.opens_in_new_slot(row)
    }

    /// Follows workspace focus to the pane `card`, so the Attention list
    /// draws its row as current. Cheap and idempotent: the application calls
    /// it after every update, and only a change of row redraws the list.
    pub fn follow_card(&mut self, card: Option<CardId>) {
        self.focused_card = card;
        self.follow_projected_card();
    }

    pub(super) fn follow_projected_card(&mut self) {
        let followed = self
            .focused_card
            .and_then(|card| self.attention_card_row(card));
        if self.followed_card != followed {
            self.followed_card = followed;
        }
    }

    /// The current pane row, while the list may draw one: a list without
    /// pane rows redraws nothing when focus moves between panes. One outside
    /// every listed project always has its row.
    pub(super) fn drawn_followed_card(&self) -> Option<CardId> {
        self.followed_card.filter(|followed| {
            self.draws_pane_rows()
                || self
                    .projected_cards()
                    .iter()
                    .any(|card| card.card == *followed && card.project.is_none())
        })
    }

    /// Whether the list draws `card`'s row as the current one.
    #[cfg(test)]
    pub(super) fn follows_card(&self, card: &SidebarCard) -> bool {
        self.followed_card == Some(card.id)
    }

    /// Every card whose attention the pane row of `row` shows: the cards of
    /// one conversation, which opening that row reads together.
    pub fn attention_cards_shown_on(&self, row: CardId) -> Vec<CardId> {
        self.attention_projection
            .as_ref()
            .map(|projection| {
                projection
                    .card_rows
                    .iter()
                    .filter(|(_, shown_on)| **shown_on == row)
                    .map(|(card, _)| *card)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The cards whose news the row of `worktree` shows. A channel's panes
    /// show theirs on the channel's row.
    pub fn unread_cards_on_worktree(
        &self,
        project: ProjectId,
        worktree: WorktreeId,
    ) -> Vec<CardId> {
        self.attention_projection
            .as_ref()
            .map(|projection| {
                projection
                    .owners
                    .iter()
                    .filter(|(card, owner)| {
                        **owner == Some((project, worktree)) && self.has_card_update(**card)
                    })
                    .map(|(card, _)| *card)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The cards [`SidebarModel::set_panes`] will ask to name.
    pub fn pane_cards(&self) -> impl Iterator<Item = CardId> + '_ {
        self.projected_cards().iter().map(|card| card.card)
    }

    /// Leaves the panes in the places of `bots` to those bots' rows: the ones
    /// in their own folders, and the ones in `channels`.
    pub fn set_bot_places(
        &mut self,
        bots: impl IntoIterator<Item = uuid::Uuid>,
        channels: impl IntoIterator<Item = ChannelId>,
    ) {
        let places = attention_inputs::BotPlaces {
            bots: bots.into_iter().collect(),
            channels: channels.into_iter().collect(),
        };
        if places != self.bot_places {
            self.bot_places = places;
            self.mark_attention_projection_dirty();
        }
    }

    pub(super) fn mark_attention_projection_dirty(&mut self) {
        if let Some(projection) = &mut self.attention_projection {
            projection.dirty = true;
            projection.dirty_cards = None;
            projection.stale_projected = None;
        }
        if self.nav.projected_attention.is_some() {
            self.nav.projected_attention = None;
        }
    }

    fn mark_card_attention_dirty(&mut self, card: CardId) {
        if let Some(projection) = &mut self.attention_projection {
            if !projection.dirty {
                projection.dirty = true;
                projection.dirty_cards = Some(vec![card]);
                projection.stale_projected = self.nav.projected_attention.take();
            } else if let Some(cards) = &mut projection.dirty_cards {
                if !cards.contains(&card) {
                    if cards.len() < 8 {
                        cards.push(card);
                    } else {
                        projection.dirty_cards = None;
                        projection.stale_projected = None;
                    }
                }
                if self.nav.projected_attention.is_some() {
                    self.nav.projected_attention = None;
                }
            } else if self.nav.projected_attention.is_some() {
                self.nav.projected_attention = None;
            }
        } else if self.nav.projected_attention.is_some() {
            self.nav.projected_attention = None;
        }
    }

    pub(super) fn change_attention(&mut self, card: CardId, change: impl FnOnce(&mut Self)) {
        let before = (self.attention_owner(card), self.card_attention(card));
        let before_provider = self
            .agent_activity
            .get(&card)
            .map(|entry| entry.activity.provider);
        change(self);
        let after = (self.attention_owner(card), self.card_attention(card));
        let after_provider = self
            .agent_activity
            .get(&card)
            .map(|entry| entry.activity.provider);
        if before == after {
            if before_provider != after_provider {
                self.mark_card_attention_dirty(card);
            }
            return;
        }
        let next_owner = after.0.filter(|_| after.1 != AttentionSummary::default());
        if before.0.is_some() || next_owner.is_some() {
            let nav = &mut *self.nav;
            if let Some(owner) = before.0 {
                nav.worktree_attention
                    .entry(owner)
                    .or_default()
                    .remove(before.1);
                nav.raw_project_attention
                    .entry(owner.0)
                    .or_default()
                    .remove(before.1);
                if nav.worktree_attention.get(&owner) == Some(&AttentionSummary::default()) {
                    nav.worktree_attention.remove(&owner);
                }
                if nav.raw_project_attention.get(&owner.0) == Some(&AttentionSummary::default()) {
                    nav.raw_project_attention.remove(&owner.0);
                }
            }
            if let Some(owner) = next_owner {
                nav.worktree_attention
                    .entry(owner)
                    .or_default()
                    .add(after.1);
                nav.raw_project_attention
                    .entry(owner.0)
                    .or_default()
                    .add(after.1);
            }
        }
        self.mark_card_attention_dirty(card);
    }

    /// Whether an attention change since the last projection moved a count
    /// between rows, so the listed rows await a refresh.
    pub fn attention_projection_stale(&self) -> bool {
        self.attention_projection
            .as_ref()
            .is_some_and(|projection| projection.dirty)
    }

    pub fn worktree_attention(&self, project: ProjectId, worktree: WorktreeId) -> AttentionSummary {
        self.nav.worktree_attention(project, worktree)
    }

    pub fn project_attention(&self, project: ProjectId) -> AttentionSummary {
        self.nav.project_attention(project)
    }

    /// Fold open conversation metadata when attention or filing changes.
    /// Drawing reads counters; it never scans transcripts or saved history.
    ///
    /// The fold is kept until attention changes, the projects' roots change,
    /// the kept pane rows change, or the workspace's open cards, their
    /// conversations and scopes, or channel membership change. An edit to
    /// anything else in the workspace, such as focus, a title or a draft,
    /// gives it a new address but costs only a comparison of those inputs.
    pub fn refresh_attention_projection(
        &mut self,
        durable: &Arc<crate::model::WorkspaceState>,
        projects: &[SidebarProject],
    ) {
        let _ = self.refresh_attention_projection_returning_panes_changed(durable, projects);
    }

    /// Like [`Self::refresh_attention_projection`], returning `false` when the
    /// projected pane list (`projected_cards()`) is guaranteed unchanged (either
    /// because the fold was already current or because only unique channeled
    /// cards were patched incrementally).
    pub fn refresh_attention_projection_returning_panes_changed(
        &mut self,
        durable: &Arc<crate::model::WorkspaceState>,
        projects: &[SidebarProject],
    ) -> bool {
        enum AttentionPlan {
            Current,
            Patch(
                Vec<(CardId, attention_inputs::Conversation, ProjectId, ChannelId)>,
                ProjectedAttention,
            ),
            Refold(Option<attention_inputs::Inputs>),
        }

        let plan = if let Some(cache) = &mut self.attention_projection {
            let inputs_ok = cache.reuse_workspace_inputs(durable, &self.bot_places);
            let roots_ok = inputs_ok && cache.roots.still_describe(projects);
            let retained_ok = roots_ok
                && cache
                    .retained_cards
                    .iter()
                    .copied()
                    .eq(retained_cards(&self.nav.retained_attention));
            if !cache.dirty && retained_ok {
                AttentionPlan::Current
            } else if cache.dirty
                && retained_ok
                && cache.retained_cards.is_empty()
                && cache.stale_projected.is_some()
                && cache.dirty_cards.as_ref().is_some_and(|dirty| {
                    !dirty.is_empty()
                        && dirty
                            .iter()
                            .all(|card| cache.channeled_unique.contains_key(card))
                })
            {
                let dirty_cards = cache.dirty_cards.take().unwrap_or_default();
                let projected = cache.stale_projected.take().unwrap();
                let updates = dirty_cards
                    .iter()
                    .map(|&card| {
                        let &(resource, project, channel) =
                            cache.channeled_unique.get(&card).unwrap();
                        (card, resource, project, channel)
                    })
                    .collect();
                AttentionPlan::Patch(updates, projected)
            } else {
                AttentionPlan::Refold(inputs_ok.then(|| std::mem::take(&mut cache.inputs)))
            }
        } else {
            AttentionPlan::Refold(None)
        };

        match plan {
            AttentionPlan::Current => {
                #[cfg(all(test, debug_assertions))]
                self.assert_attention_projection_current(durable, projects);
                false
            }
            AttentionPlan::Patch(updates, mut projected) => {
                let mut summaries = Vec::with_capacity(updates.len());
                for (card, resource, project, channel) in updates {
                    summaries.push((card, resource, project, channel, self.card_attention(card)));
                }
                if let Some(cache) = self.attention_projection.as_mut() {
                    for (card, resource, project, channel, new_summary) in summaries {
                        let old_summary = projected.channels.get(&channel).and_then(|entries| {
                            entries
                                .binary_search_by_key(&resource, |(r, _)| *r)
                                .ok()
                                .map(|idx| entries[idx].1)
                        });
                        if new_summary == AttentionSummary::default() {
                            cache.owners.remove(&card);
                            if let Some(entries) = projected.channels.get_mut(&channel) {
                                if let Ok(idx) =
                                    entries.binary_search_by_key(&resource, |(r, _)| *r)
                                {
                                    entries.remove(idx);
                                }
                                if entries.is_empty() {
                                    projected.channels.remove(&channel);
                                }
                            }
                            if let Some(old) = old_summary
                                && let Some(project_summary) = projected.projects.get_mut(&project)
                            {
                                project_summary.remove(old);
                                if *project_summary == AttentionSummary::default() {
                                    projected.projects.remove(&project);
                                }
                            }
                        } else {
                            cache.owners.insert(card, None);
                            let entries = projected.channels.entry(channel).or_default();
                            match entries.binary_search_by_key(&resource, |(r, _)| *r) {
                                Ok(idx) => entries[idx].1 = new_summary,
                                Err(idx) => entries.insert(idx, (resource, new_summary)),
                            }
                            let project_summary = projected.projects.entry(project).or_default();
                            if let Some(old) = old_summary {
                                project_summary.remove(old);
                            }
                            project_summary.add(new_summary);
                        }
                    }
                    cache.dirty = false;
                }
                if self.nav.projected_attention.as_ref() != Some(&projected) {
                    self.nav.projected_attention = Some(projected);
                }
                self.follow_projected_card();
                #[cfg(all(test, debug_assertions))]
                self.assert_attention_projection_current(durable, projects);
                false
            }
            AttentionPlan::Refold(reused_inputs) => {
                let inputs = reused_inputs
                    .unwrap_or_else(|| attention_inputs::Inputs::read(durable, &self.bot_places));
                self.fold_attention(durable, inputs, projects);
                true
            }
        }
    }

    /// Fails unless folding attention again would give what the cache holds:
    /// its key leaves out nothing the fold reads.
    #[cfg(all(test, debug_assertions))]
    pub(super) fn assert_attention_projection_current(
        &self,
        durable: &Arc<crate::model::WorkspaceState>,
        projects: &[SidebarProject],
    ) {
        let mut fresh = self.clone();
        fresh.fold_attention(
            durable,
            attention_inputs::Inputs::read(durable, &self.bot_places),
            projects,
        );
        assert_eq!(
            fresh.attention_projection, self.attention_projection,
            "the attention cache kept a fold its inputs no longer give"
        );
        assert_eq!(
            fresh.nav.projected_attention, self.nav.projected_attention,
            "the navigation projected attention diverged from the fold"
        );
    }

    pub(super) fn fold_attention(
        &mut self,
        durable: &Arc<crate::model::WorkspaceState>,
        inputs: attention_inputs::Inputs,
        projects: &[SidebarProject],
    ) {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.attention_projection_rebuilds += 1;
        }
        let roots = self
            .attention_projection
            .as_mut()
            .map(|last| std::mem::take(&mut last.roots))
            .and_then(|mut roots| roots.still_describe(projects).then_some(roots))
            .unwrap_or_else(|| ListedRoots::read(projects));
        #[cfg(all(test, debug_assertions))]
        assert_eq!(
            roots,
            ListedRoots::read(projects),
            "the fold kept checkouts the projects no longer list"
        );
        // A pane row kept after its read has no attention left to say where
        // it is, and a pane with no recorded scope has nothing else; it stays
        // where it was listed.
        let kept: BTreeMap<CardId, (ProjectId, Option<WorktreeId>)> = self
            .projected_cards()
            .iter()
            .filter(|card| {
                self.nav
                    .retained_attention
                    .contains_key(&SelectionRow::Card(card.card))
            })
            .filter_map(|card| Some((card.card, (card.project?, card.worktree))))
            .collect();
        // A filing that is no row's own path, as the Git directory that stood
        // for a main checkout, is where the workspace resolved it to. One two
        // rows share is in neither.
        let filed = |card: CardId, scope: &Path| {
            roots
                .at(scope)
                .unwrap_or_else(|| self.pane_checkouts.get(&card).copied())
        };
        let mut channels = BTreeMap::new();
        for &(card, project, channel) in &inputs.members {
            let owner = (project, channel);
            channels
                .entry(card)
                .and_modify(|old| {
                    if *old != Some(owner) {
                        *old = None;
                    }
                })
                .or_insert(Some(owner));
        }
        // Shared native/console recipes can have one logical Session UUID.
        // Count it once, and refuse conflicting project attribution.
        let mut conversations: BTreeMap<
            _,
            Option<(ProjectId, Option<WorktreeId>, AttentionSummary)>,
        > = BTreeMap::new();
        let mut card_resources = BTreeMap::new();
        // Each conversation's first open chat or terminal card outside every
        // channel, by workspace position, with whether any of its cards is in
        // a channel: the channel's row speaks for those.
        let mut panes: Vec<(usize, _, CardId, bool, Option<Provider>)> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut channeled = BTreeSet::new();
        // Which conversation each channel holds, with the channel's project.
        let mut channel_conversations = BTreeSet::new();
        // Cards with nothing to show, which still lead to their
        // conversation's row when it has one: focusing one draws that row
        // as current.
        let mut quiet = Vec::new();
        // Conversations with news that no loaded project could own. A quiet
        // card of one must not file that news under its own project.
        let mut unowned = BTreeSet::new();
        // The panes no loaded project holds, or which of two does is
        // unclear. Their rows follow the projects, so each is still found.
        let mut outside: Vec<(usize, _, CardId, bool, Option<Provider>)> = Vec::new();
        let provider = |card: &attention_inputs::Card| {
            card.pane.provider().or_else(|| {
                self.agent_activity
                    .get(&card.id)
                    .map(|entry| entry.activity.provider)
            })
        };
        // Everything each conversation's cards have to show, for those.
        let mut news: BTreeMap<_, AttentionSummary> = BTreeMap::new();
        for (position, card) in inputs.cards.iter().enumerate() {
            let resource = card.conversation;
            let summary = self.card_attention(card.id);
            // Inventory-only draft aliases carry no attention evidence. They
            // cannot veto the canonical card selected by journal attribution.
            // A pane row kept after its read has none either, and stays.
            if summary == AttentionSummary::default()
                && !self
                    .nav
                    .retained_attention
                    .contains_key(&SelectionRow::Card(card.id))
            {
                quiet.push((position, card, resource));
                continue;
            }
            news.entry(resource).or_default().union(summary);
            let owner = if let Some(channel) = channels.get(&card.id) {
                channel.map(|owner| owner.0)
            } else if let Some(scope) = &card.scope {
                filed(card.id, scope).map(|owner| owner.0)
            } else {
                self.attention_place(card.id)
                    .map(|owner| owner.0)
                    .or_else(|| kept.get(&card.id).map(|(project, _)| *project))
            };
            let Some(owner) = owner.filter(|owner| roots.has_project(*owner)) else {
                unowned.insert(resource);
                card_resources.insert(card.id, resource);
                if !channels.contains_key(&card.id) && card.pane.is_pane() {
                    outside.push((
                        position,
                        resource,
                        card.id,
                        card.pane.is_terminal(),
                        provider(card),
                    ));
                }
                continue;
            };
            // A channel's pane is opened, read and cleared from its channel
            // row; no worktree row shows it, even though it keeps the scope of
            // the checkout its agent runs in. Counting it on that worktree
            // left a bell there that nothing under it could clear.
            let worktree = if channels.contains_key(&card.id) {
                None
            } else if let Some(scope) = &card.scope {
                filed(card.id, scope)
            } else {
                self.attention_place(card.id).or_else(|| {
                    kept.get(&card.id)
                        .and_then(|(project, worktree)| Some((*project, (*worktree)?)))
                })
            }
            .filter(|(project, _)| *project == owner)
            .filter(|owner| roots.has(*owner))
            .map(|(_, worktree)| worktree);
            card_resources.insert(card.id, resource);
            if let Some(&Some((project, channel))) = channels.get(&card.id) {
                channel_conversations.insert((channel, resource, project));
            }
            if channels.contains_key(&card.id) {
                channeled.insert(resource);
            } else if card.pane.is_pane() && seen.insert(resource) {
                panes.push((
                    position,
                    resource,
                    card.id,
                    card.pane.is_terminal(),
                    provider(card),
                ));
            }
            conversations
                .entry(resource)
                .and_modify(|old| {
                    if let Some((project, current_worktree, current)) = old {
                        if *project != owner {
                            *old = None;
                        } else {
                            if *current_worktree != worktree {
                                *current_worktree = None;
                            }
                            current.union(summary);
                        }
                    }
                })
                .or_insert(Some((owner, worktree, summary)));
        }
        // A conversation none of whose cards has anything to show still has
        // a pane, which the list names while its checkout is hidden. Only
        // the checkout its cards are open in can place it in a project: the
        // recorded scope, or else the one the workspace files the launch
        // directory under, as for a plain terminal opened in a checkout.
        let mut idle: BTreeMap<_, Option<(ProjectId, Option<WorktreeId>)>> = BTreeMap::new();
        for &(position, card, resource) in &quiet {
            if conversations.contains_key(&resource) || unowned.contains(&resource) {
                continue;
            }
            if channels.contains_key(&card.id) {
                channeled.insert(resource);
                continue;
            }
            if !card.pane.is_pane() {
                continue;
            }
            let placed = match &card.scope {
                Some(scope) => filed(card.id, scope),
                None => self.pane_checkouts.get(&card.id).copied(),
            };
            let Some((owner, worktree)) = placed.filter(|owner| roots.has(*owner)) else {
                outside.push((
                    position,
                    resource,
                    card.id,
                    card.pane.is_terminal(),
                    provider(card),
                ));
                continue;
            };
            idle.entry(resource)
                .and_modify(|old| {
                    if let Some((project, current)) = old {
                        if *project != owner {
                            *old = None;
                        } else if *current != Some(worktree) {
                            *current = None;
                        }
                    }
                })
                .or_insert(Some((owner, Some(worktree))));
            if seen.insert(resource) {
                panes.push((
                    position,
                    resource,
                    card.id,
                    card.pane.is_terminal(),
                    provider(card),
                ));
            }
        }
        panes.sort_by_key(|(position, ..)| *position);
        let mut cards = Vec::new();
        let mut rows = BTreeMap::new();
        for (position, resource, card, terminal, provider) in panes {
            if channeled.contains(&resource) {
                continue;
            }
            let Some((project, worktree, summary)) =
                conversations.get(&resource).copied().flatten().or_else(|| {
                    let (project, worktree) = idle.get(&resource).copied().flatten()?;
                    Some((project, worktree, AttentionSummary::default()))
                })
            else {
                outside.push((position, resource, card, terminal, provider));
                continue;
            };
            rows.insert(resource, card);
            cards.push(ProjectedCard {
                card,
                project: Some(project),
                worktree,
                folder: None,
                terminal,
                provider,
                summary,
            });
        }
        outside.sort_by_key(|(position, ..)| *position);
        for (position, resource, card, terminal, provider) in outside {
            // Another card's row, in its project or here, already leads to
            // the conversation.
            if channeled.contains(&resource) || rows.contains_key(&resource) {
                continue;
            }
            let summary = news.get(&resource).copied().unwrap_or_default();
            // A sign-in or an install is no work in the folder it runs in.
            // One the person dealt with keeps its row as any other does.
            if inputs.cards[position].pane.is_errand()
                && !summary.waits_on_user()
                && !self
                    .nav
                    .retained_attention
                    .contains_key(&SelectionRow::Card(card))
            {
                continue;
            }
            rows.insert(resource, card);
            cards.push(ProjectedCard {
                card,
                project: None,
                worktree: None,
                folder: inputs.cards[position].folder().map(Path::to_path_buf),
                terminal,
                provider,
                summary,
            });
        }
        let card_rows = card_resources
            .iter()
            .map(|(card, resource)| (*card, *resource))
            .chain(quiet.iter().map(|(_, card, resource)| (card.id, *resource)))
            .filter_map(|(card, resource)| Some((card, *rows.get(&resource)?)))
            .collect();
        let owners = card_resources
            .into_iter()
            .map(|(card, resource)| {
                let owner = conversations.get(&resource).copied().flatten().and_then(
                    |(project, worktree, _)| worktree.map(|worktree| (project, worktree)),
                );
                (card, owner)
            })
            .collect();
        let mut channel_shares: BTreeMap<ChannelId, Vec<_>> = BTreeMap::new();
        for (channel, resource, project) in channel_conversations {
            if let Some(Some((owner, _, summary))) = conversations.get(&resource)
                && *owner == project
            {
                channel_shares
                    .entry(channel)
                    .or_default()
                    .push((resource, *summary));
            }
        }
        let mut summaries: BTreeMap<ProjectId, AttentionSummary> = BTreeMap::new();
        let mut worktrees: BTreeMap<(ProjectId, WorktreeId), AttentionSummary> = BTreeMap::new();
        for (owner, worktree, summary) in conversations.into_values().flatten() {
            summaries.entry(owner).or_default().add(summary);
            if let Some(worktree) = worktree {
                worktrees.entry((owner, worktree)).or_default().add(summary);
            }
        }
        let mut conversation_counts = HashMap::<attention_inputs::Conversation, usize>::new();
        for card in &inputs.cards {
            *conversation_counts.entry(card.conversation).or_insert(0) += 1;
        }
        let channeled_unique = inputs
            .cards
            .iter()
            .filter_map(|card| {
                if conversation_counts.get(&card.conversation) != Some(&1) {
                    return None;
                }
                let &(project, channel) = channels.get(&card.id)?.as_ref()?;
                roots
                    .has_project(project)
                    .then_some((card.id, (card.conversation, project, channel)))
            })
            .collect();
        self.attention_projection = Some(AttentionProjection {
            dirty: false,
            owners,
            cards,
            card_rows,
            source: Arc::downgrade(durable),
            inputs,
            retained_cards: retained_cards(&self.nav.retained_attention).collect(),
            roots,
            dirty_cards: None,
            stale_projected: None,
            channeled_unique,
        });
        let projected = ProjectedAttention {
            projects: summaries,
            worktrees,
            channels: channel_shares,
        };
        if self.nav.projected_attention.as_ref() != Some(&projected) {
            self.nav.projected_attention = Some(projected);
        }
        self.follow_projected_card();
    }

    /// Follow the focused repository pane's file and comparison.
    pub fn select_file(
        &mut self,
        key: &ActiveWorktreeKey,
        selected: Option<(&Path, Option<&DiffBasis>)>,
    ) {
        if self.active_worktree.as_ref() != Some(key) {
            return;
        }
        let current = self
            .worktree_view
            .panel_selection
            .as_ref()
            .map(|selection| (selection.path.as_path(), selection.basis.as_ref()));
        if current != selected {
            self.worktree_view.panel_selection = selected.and_then(|(path, basis)| {
                Some(PanelSelection {
                    path: RepoPath::parse(path).ok()?,
                    basis: basis.cloned(),
                })
            });
        }
    }

    /// Marks what was just opened in `key`, unless the panel shows another
    /// worktree, whose file of the same name it is not.
    fn select_opened(
        &mut self,
        key: &ActiveWorktreeKey,
        path: &RepoPath,
        basis: Option<DiffBasis>,
    ) {
        if self.is_primary_worktree(key) {
            self.worktree_view.panel_selection = Some(PanelSelection {
                path: path.clone(),
                basis,
            });
        }
    }

    pub fn directory_is_expanded(&self, path: &RepoPath) -> bool {
        self.worktree_view.expanded_directories.contains(path)
    }

    /// Opens the folder at `path` in the file tree of the checkout at
    /// `worktree`, and each it is in: now, or as that checkout's files are
    /// next shown. Says whether any was closed.
    pub fn expand_directories_to(&mut self, worktree: &Path, path: &RepoPath) -> bool {
        let shown = self
            .active_worktree
            .as_ref()
            .is_some_and(|key| key.canonical_path == worktree);
        let view = if shown {
            &mut self.worktree_view
        } else {
            let parked = &mut self.parked_views;
            let index = parked.iter().position(|(path, _)| path == worktree);
            let index = index.unwrap_or_else(|| {
                if parked.len() == PARKED_VIEWS {
                    parked.pop_front();
                }
                parked.push_back((worktree.to_path_buf(), WorktreeView::default()));
                parked.len() - 1
            });
            &mut parked[index].1
        };
        let mut opened = false;
        for folder in path.as_path().ancestors() {
            // The last ancestor is the tree's own root, which is no path.
            if let Ok(folder) = RepoPath::parse(folder) {
                opened |= view.expanded_directories.insert(folder);
            }
        }
        opened
    }

    pub fn expanded_directory_paths(&self) -> impl Iterator<Item = &RepoPath> {
        self.worktree_view.expanded_directories.iter()
    }

    pub fn query(&self) -> &str {
        &self.nav.query
    }

    pub fn filter(&self) -> SidebarFilter {
        self.nav.filter
    }

    pub fn controls_expanded(&self) -> bool {
        self.nav.controls_expanded
    }

    pub fn in_progress_collapsed(&self) -> bool {
        !self.nav.in_progress_open
    }

    /// Toggles Working for a press the application handles, and says
    /// whether that press asks to fold it.
    ///
    /// Folding takes the rows out of the tree, so the fold waits until a
    /// probe of the tree drawn now says whether one of them has keyboard
    /// focus; [`Self::fold_in_progress`] then lands it. Unfolding is
    /// immediate. Each press toggles what the section will be, a fold still
    /// waiting included, so two quick presses leave it as it was however
    /// their probes interleave.
    pub fn toggle_in_progress(&mut self) -> bool {
        if !self.nav.in_progress_open {
            self.unfold_in_progress();
        } else {
            self.in_progress_fold_pending = !self.in_progress_fold_pending;
        }
        self.in_progress_fold_pending
    }

    /// Lands the fold [`Self::toggle_in_progress`] asked for, and says
    /// whether there was one: a later press may have taken it back.
    pub fn fold_in_progress(&mut self) -> bool {
        let pending = std::mem::take(&mut self.in_progress_fold_pending);
        if pending {
            let nav = &mut *self.nav;
            nav.in_progress_open = false;
            if let Some(hold) = nav.list_hold.get_mut() {
                hold.in_progress = Default::default();
            }
        }
        pending
    }

    /// Unfolds Working, so a row in it can be shown, and drops any fold
    /// still waiting on its probe.
    pub fn unfold_in_progress(&mut self) {
        if !self.nav.in_progress_open {
            self.nav.in_progress_open = true;
        }
        self.in_progress_fold_pending = false;
    }

    /// The worktree the source-control panel is bound to.
    pub fn active_worktree(&self) -> Option<&ActiveWorktreeKey> {
        self.active_worktree.as_ref()
    }

    /// Binds the source-control and file panels to `worktree` rather than the
    /// one focus names, or follows focus again with `None`. The list's
    /// selection keeps following focus either way. Takes effect at the next
    /// [`Self::sync_active_worktree`].
    pub fn pin_panel_worktree(&mut self, worktree: Option<ActiveWorktreeKey>) {
        self.panel_pin = worktree;
    }

    /// The row the list draws as current: the worktree focus names,
    /// otherwise the user's selection.
    #[cfg(test)]
    pub(super) fn drawn_selection(&self) -> Option<SidebarSelection> {
        self.nav.drawn_selection()
    }

    pub fn files_query(&self) -> &str {
        &self.worktree_view.files_query
    }

    pub fn commit_message(&self) -> &str {
        &self.commit_draft.message
    }

    pub fn commit_message_for(&self, key: &ActiveWorktreeKey) -> &str {
        &self.commit_draft_for(key).message
    }

    /// Updates the set of worktrees displayed in secondary open inspectors so
    /// git confirmations (abort, conflict markers) apply to them too.
    pub fn set_secondary_worktrees(&mut self, keys: HashSet<ActiveWorktreeKey>) {
        self.secondary_worktrees = keys;
    }

    pub(super) fn is_primary_worktree(&self, key: &ActiveWorktreeKey) -> bool {
        match self.active_worktree.as_ref() {
            Some(active) => active.canonical_path == key.canonical_path,
            None => {
                !self.parked_commit_drafts.contains_key(&key.canonical_path)
                    && !self
                        .secondary_worktrees
                        .iter()
                        .any(|secondary| secondary.canonical_path == key.canonical_path)
            }
        }
    }

    pub(super) fn is_active_worktree(&self, key: &ActiveWorktreeKey) -> bool {
        self.active_worktree.as_ref() == Some(key) || self.secondary_worktrees.contains(key)
    }

    pub(super) fn commit_draft_for(&self, key: &ActiveWorktreeKey) -> &CommitDraft {
        if self.is_primary_worktree(key) {
            &self.commit_draft
        } else {
            self.parked_commit_drafts
                .get(&key.canonical_path)
                .unwrap_or(&self.empty_commit_draft)
        }
    }

    pub(super) fn commit_draft_mut_for(&mut self, key: &ActiveWorktreeKey) -> &mut CommitDraft {
        if self.is_primary_worktree(key) {
            &mut self.commit_draft
        } else {
            self.parked_commit_drafts
                .entry(key.canonical_path.clone())
                .or_default()
        }
    }

    /// The discard awaiting confirmation, which the application mounts with
    /// [`discard_confirmation_dialog`].
    pub fn pending_discard(&self) -> Option<&DiscardConfirmation> {
        self.discard.as_ref()
    }

    /// The latest discard in this worktree that can still be undone.
    pub fn discard_undo(&self, key: &ActiveWorktreeKey) -> Option<&SavedDiscard> {
        self.discard_undos.get(key)?.last()
    }

    /// Offers to undo a finished discard. An earlier one is offered again
    /// once this one is undone or dismissed.
    pub fn offer_discard_undo(&mut self, key: &ActiveWorktreeKey, undo: SavedDiscard) {
        let undos = self.discard_undos.entry(key.clone()).or_default();
        undos.retain(|offered| offered.recovery != undo.recovery);
        undos.push(undo);
    }

    /// Offers what discards from before this window kept, behind any made in
    /// it since.
    pub fn offer_kept_discards(&mut self, key: &ActiveWorktreeKey, kept: KeptDiscards) {
        let KeptDiscards {
            undoable,
            mut stranded,
        } = kept;
        let mut undos: Vec<_> = undoable.into_iter().rev().collect();
        for undo in self.discard_undos.remove(key).unwrap_or_default() {
            undos.retain(|earlier| earlier.recovery != undo.recovery);
            undos.push(undo);
        }
        if !undos.is_empty() {
            self.discard_undos.insert(key.clone(), undos);
        }
        stranded.reverse();
        self.stranded_discards.insert(key.clone(), stranded);
    }

    /// The latest discard that can't be undone in this worktree, though its
    /// copies are kept.
    pub fn stranded_discard(&self, key: &ActiveWorktreeKey) -> Option<&StrandedDiscard> {
        self.stranded_discards.get(key)?.last()
    }

    /// Records what undoing the discard `recovery` names put back. What it
    /// refused stays on offer while its copies are kept.
    pub fn settle_discard_undo(
        &mut self,
        key: &ActiveWorktreeKey,
        recovery: &str,
        undone: &Discarded,
    ) {
        let Some(undos) = self.discard_undos.get_mut(key) else {
            return;
        };
        if undone.recovery.is_none() {
            undos.retain(|undo| undo.recovery != recovery);
        } else if let Some(undo) = undos.iter_mut().find(|undo| undo.recovery == recovery) {
            let restored = undone
                .outcome
                .applied_paths()
                .iter()
                .collect::<HashSet<_>>();
            undo.paths.retain(|path| !restored.contains(path));
        }
        if undos.is_empty() {
            self.discard_undos.remove(key);
        }
    }

    /// The stash as last read for `key`; `None` where it can't be used.
    pub fn stashes(&self, key: &ActiveWorktreeKey) -> Option<&[Stash]> {
        self.stashes.get(key).map(Vec::as_slice)
    }

    /// The expanded stash and its loaded files for `key`.
    pub fn expanded_stash(&self, key: &ActiveWorktreeKey) -> Option<&StashFiles> {
        self.expanded_stash.get(key)
    }

    /// The Git command awaiting confirmation, which the application mounts
    /// with [`git_confirmation_dialog`].
    pub fn pending_git_confirmation(&self) -> Option<&GitConfirmation> {
        self.git_confirmation.as_ref()
    }

    /// Whether a confirmation `action` matches the dialog currently mounted in
    /// this sidebar state. Non-confirmation actions always return `true`.
    ///
    /// Only the exact request displayed by the mounted dialog may destroy
    /// files or run a confirmed Git mutation; stale or forged confirmations
    /// return `false`.
    pub fn accepts_confirmation(&self, action: &SidebarAction) -> bool {
        match action {
            SidebarAction::ConfirmDiscard { key, request } => {
                request.confirmed
                    && self.pending_discard().is_some_and(|pending| {
                        pending.key == *key
                            && pending.request.worktree == request.worktree
                            && pending.request.tracked == request.tracked
                            && pending.request.untracked == request.untracked
                    })
            }
            SidebarAction::ConfirmStageConflictMarkers { .. }
            | SidebarAction::ConfirmAbortOperation { .. }
            | SidebarAction::ConfirmDropStash { .. } => {
                self.pending_git_confirmation()
                    .map(GitConfirmation::confirm_action)
                    .as_ref()
                    == Some(action)
            }
            _ => true,
        }
    }

    pub fn publish_draft(&self) -> Option<&PublishDraft> {
        self.publish.as_ref()
    }

    /// Whether `key`'s panel is asking how to pull.
    pub fn asks_how_to_pull(&self, key: &ActiveWorktreeKey) -> bool {
        self.pull_choice.as_ref() == Some(key)
    }

    /// Puts the question away once a read shows it settled some other way, as
    /// by an agent, so it doesn't come back when the branches next diverge.
    pub fn settle_pull_choice(&mut self, source: &SourceControlModel) {
        if self.asks_how_to_pull(&source.key)
            && matches!(source.data_state, SidebarDataState::Ready)
            && !source.can_ask_how_to_pull()
        {
            self.pull_choice = None;
        }
    }

    /// Clears the commit input. A successful commit calls this; a failed one
    /// must not, because the message is the user's work.
    pub fn clear_commit_message(&mut self) {
        self.commit_draft = CommitDraft::default();
    }

    pub fn submitted_commit_revision(
        &self,
        key: &ActiveWorktreeKey,
        message: &str,
        amend: bool,
    ) -> Option<u64> {
        let draft = if self.is_primary_worktree(key) {
            Some(&self.commit_draft)
        } else {
            self.parked_commit_drafts.get(&key.canonical_path)
        }?;
        (draft.message == message && draft.amend == amend).then_some(draft.revision)
    }

    /// Settle only the submitted draft, including while another tree is bound.
    pub fn clear_submitted_commit(&mut self, key: &ActiveWorktreeKey, revision: u64) {
        let draft = if self.is_primary_worktree(key) {
            Some(&mut self.commit_draft)
        } else {
            self.parked_commit_drafts.get_mut(&key.canonical_path)
        };
        if let Some(draft) = draft
            && draft.revision == revision
        {
            *draft = CommitDraft::default();
        }
    }

    /// The commit messages the person wrote and has not committed, for the
    /// window to save. One still as Git prepared it is read from Git again.
    pub fn unsent_commits(&self) -> BTreeMap<PathBuf, UnsentCommit> {
        self.active_worktree
            .iter()
            .map(|key| (&key.canonical_path, &self.commit_draft))
            .chain(&self.parked_commit_drafts)
            // JSON, which keeps them, can't name any other path.
            .filter(|(path, draft)| path.to_str().is_some() && draft.is_written())
            .map(|(path, draft)| {
                let unsent = UnsentCommit {
                    message: draft.message.clone(),
                    amend: draft.amend,
                    amends: draft.amended.as_ref().map(|amended| amended.head.clone()),
                    prepared: draft.adopted.as_ref().map(|(message, _)| message.clone()),
                };
                (path.clone(), unsent)
            })
            .collect()
    }

    /// Whether nothing is begun for the next commit of the checkout at
    /// `path`: no message, not even Git's own, and no commit to amend.
    pub fn commit_is_blank(&self, path: &Path) -> bool {
        let draft = self
            .active_worktree
            .as_ref()
            .filter(|key| key.canonical_path == path)
            .map(|_| &self.commit_draft)
            .or_else(|| self.parked_commit_drafts.get(path));
        draft.is_none_or(|draft| draft.message.is_empty() && !draft.amend)
    }

    /// Puts back the commit messages a window saved.
    pub fn restore_unsent_commits(&mut self, unsent: BTreeMap<PathBuf, UnsentCommit>) {
        for (path, unsent) in unsent {
            self.commit_generation = self.commit_generation.wrapping_add(1);
            let mut draft = CommitDraft {
                amend: unsent.amend,
                revision: self.commit_generation,
                // Edited since, so at no revision of this draft.
                adopted: unsent.prepared.map(|message| (message, 0)),
                amended: unsent.amends.map(|head| AmendedCommit {
                    head,
                    revision: None,
                    unread: false,
                }),
                ..CommitDraft::default()
            };
            fill_commit_draft_entry(&mut draft, &unsent.message);
            if self
                .active_worktree
                .as_ref()
                .is_some_and(|key| key.canonical_path == path)
            {
                self.commit_draft = draft;
            } else {
                self.parked_commit_drafts.insert(path, draft);
            }
        }
    }

    /// Drops what was written and opened for the worktree at `path`, which was
    /// deleted with the changes it was about.
    pub fn forget_worktree(&mut self, path: &Path) {
        self.parked_commit_drafts.remove(path);
        self.parked_views.retain(|(parked, _)| parked != path);
        if self
            .active_worktree
            .as_ref()
            .is_some_and(|key| key.canonical_path == path)
        {
            self.commit_draft = CommitDraft::default();
            self.worktree_view = WorktreeView::default();
        }
    }

    pub(super) fn revise_commit_draft_for(&mut self, key: &ActiveWorktreeKey) {
        self.commit_generation = self.commit_generation.wrapping_add(1);
        let revision = self.commit_generation;
        self.commit_draft_mut_for(key).revision = revision;
    }

    /// Replaces the draft with `message`: its first line the subject, the
    /// rest the description.
    pub(super) fn fill_commit_draft_for(&mut self, key: &ActiveWorktreeKey, message: &str) {
        self.revise_commit_draft_for(key);
        fill_commit_draft_entry(self.commit_draft_mut_for(key), message);
    }

    /// Fills an empty commit draft with the message Git prepared for the
    /// merge, cherry-pick or revert in progress, which is the message
    /// `git commit` would have opened its editor on. Called once a read of
    /// a worktree the panel or an inspector shows is in.
    ///
    /// The message is adopted once per operation: a draft the user emptied
    /// stays empty. A draft still holding exactly the adopted text is
    /// cleared when the operation ends without it, by an abort or outside
    /// this application, so a finished merge's message is not left behind
    /// for an unrelated commit.
    pub fn adopt_operation_message(&mut self, source: &SourceControlModel) {
        let key = &source.key;
        if !matches!(source.data_state, SidebarDataState::Ready) || !self.is_active_worktree(key) {
            return;
        }
        if source.operation.is_some() {
            // Read for an amend, which isn't on offer now. The next commit is
            // the operation's.
            self.release_amended_message(key);
        }
        let prepared = source
            .operation
            .as_ref()
            .and_then(|operation| operation.message.as_deref());
        let draft = self.commit_draft_for(key);
        let adopted = draft.adopted.as_ref();
        let untouched = adopted.is_some_and(|(_, revision)| *revision == draft.revision);
        if untouched && adopted.map(|(message, _)| message.as_str()) != prepared {
            *self.commit_draft_mut_for(key) = CommitDraft::default();
        }
        let Some(prepared) = prepared else {
            return;
        };
        let draft = self.commit_draft_for(key);
        // Amend is hidden while an operation is stopped, so a tick left
        // from before does not keep the prepared message out.
        if draft.message.is_empty()
            && draft.adopted.as_ref().map(|(message, _)| message.as_str()) != Some(prepared)
        {
            self.fill_commit_draft_for(key, prepared);
            let draft = self.commit_draft_mut_for(key);
            draft.adopted = Some((prepared.to_owned(), draft.revision));
        }
    }

    /// The commit whose message the draft for `source` now needs, once per
    /// commit: Amend is ticked and nothing was typed. A message taken from an
    /// earlier commit, and not edited since, makes way for the new one's. One
    /// the user wrote stays that earlier commit's; see
    /// [`Self::amends_another_commit`].
    pub fn wants_amended_message(&mut self, source: &SourceControlModel) -> Option<String> {
        if source.operation.is_some() {
            self.release_amended_message(&source.key);
            return None;
        }
        // The draft being committed is settled first. A read that sees the
        // new commit before then must not touch it.
        let head = source.head_oid.as_deref()?;
        let draft = self.commit_draft_for(&source.key);
        if !draft.amend || source.mutation == Some(MutationKind::Commit) {
            return None;
        }
        if let Some(amended) = &draft.amended {
            let written = !draft.message.is_empty() && amended.revision != Some(draft.revision);
            if written || amended.head == head && !amended.unread {
                return None;
            }
        }
        self.drop_amended_message(&source.key);
        let draft = self.commit_draft_mut_for(&source.key);
        draft.amended = Some(AmendedCommit {
            head: head.to_owned(),
            revision: None,
            unread: false,
        });
        draft.message.is_empty().then(|| head.to_owned())
    }

    /// The commit the draft for `key` was written to amend.
    pub fn amended_commit(&self, key: &ActiveWorktreeKey) -> Option<&str> {
        let draft = self.commit_draft_for(key);
        let amended = draft.amended.as_ref().filter(|_| draft.amend)?;
        Some(&amended.head)
    }

    /// The commit that amending `source`'s last one replaces, as the person
    /// saw it: the one the message was written for, else the one shown.
    pub fn commit_to_amend(&self, source: &SourceControlModel) -> Option<crate::repository::Oid> {
        let head = self
            .amended_commit(&source.key)
            .or(source.head_oid.as_deref())?;
        crate::repository::Oid::parse_object(head).ok()
    }

    /// Whether the message in the box was written to amend a commit that is
    /// no longer the last one.
    pub(super) fn amends_another_commit(&self, source: &SourceControlModel) -> bool {
        source.operation.is_none()
            && source.head_oid.is_some()
            && source.mutation != Some(MutationKind::Commit)
            && self
                .amended_commit(&source.key)
                .is_some_and(|amended| source.head_oid.as_deref() != Some(amended))
    }

    /// Lets go of the last commit when its message isn't the user's own, for
    /// the message of the operation in progress.
    fn release_amended_message(&mut self, key: &ActiveWorktreeKey) {
        let draft = self.commit_draft_for(key);
        if draft.amended.as_ref().is_some_and(|amended| {
            draft.message.is_empty() || amended.revision == Some(draft.revision)
        }) {
            self.drop_amended_message(key);
        }
    }

    /// Clears a message that was read from the last commit and is still as
    /// it was read. One the user edited is theirs, and stays.
    fn drop_amended_message(&mut self, key: &ActiveWorktreeKey) {
        let draft = self.commit_draft_for(key);
        let Some(amended) = &draft.amended else {
            return;
        };
        if amended.revision == Some(draft.revision) {
            self.fill_commit_draft_for(key, "");
        }
        self.commit_draft_mut_for(key).amended = None;
    }

    /// Rebinds the source-control panel after a focus or model change.
    ///
    /// A card that names a known worktree always takes over. A card that names
    /// none - a browser, a pull-request card, or a terminal outside every
    /// worktree - preserves the last valid key, but only while that worktree
    /// still exists: once it is closed or removed, the panel falls back to
    /// whatever the currently focused card names, and to nothing if it names
    /// no worktree either.
    ///
    /// Returns true when the bound worktree changed, which is the application's
    /// signal to load a snapshot for the new one.
    ///
    /// A pinned worktree binds the panel instead while it still exists; the
    /// list's selection and disclosure follow focus regardless, so choosing a
    /// worktree for the panel never moves the list.
    pub fn sync_active_worktree(&mut self, model: &SidebarModel, focus: &SidebarFocus) -> bool {
        let named = focus.path().and_then(|path| model.worktree_at(path));
        self.sync_named_worktree(model, focus, named)
    }

    /// [`Self::sync_active_worktree`] for a caller that has looked up `named`,
    /// the worktree at the path `focus` names.
    pub fn sync_named_worktree(
        &mut self,
        model: &SidebarModel,
        focus: &SidebarFocus,
        named: Option<ActiveWorktreeKey>,
    ) -> bool {
        let followed = match named {
            Some(key) => Some(key),
            None if *focus == SidebarFocus::Removed => None,
            None => self
                .nav
                .followed_worktree
                .clone()
                .filter(|key| model.contains_worktree(key)),
        };
        let next_selection = followed.as_ref().map(|key| {
            if model
                .project(key.project_id)
                .is_some_and(|project| project.kind == ProjectKind::Folder)
            {
                SidebarSelection::Project(key.project_id)
            } else {
                SidebarSelection::Worktree {
                    project_id: key.project_id,
                    worktree_id: key.worktree_id,
                }
            }
        });
        let reveal_non_primary = !self.nav.channel_selected
            && self.nav.followed_worktree != followed
            && followed.as_ref().is_some_and(|key| {
                model.project(key.project_id).is_some_and(|project| {
                    project.worktrees.iter().any(|worktree| {
                        worktree.id == key.worktree_id
                            && !project.is_primary_worktree(&worktree.path)
                    })
                })
            });
        let pinned = self.panel_pin.clone();
        let pinned = pinned.filter(|key| model.contains_worktree(key));
        let next = pinned.or_else(|| followed.clone());
        if self.nav.selection != next_selection
            || self.nav.followed_worktree != followed
            || reveal_non_primary
        {
            let nav = &mut *self.nav;
            nav.selection = next_selection;
            if reveal_non_primary && let Some(key) = &followed {
                nav.expanded_worktree_groups.insert(key.project_id);
                nav.collapsed_projects.remove(&key.project_id);
            }
            nav.followed_worktree = followed;
        }
        if self.active_worktree == next {
            return false;
        }
        if let Some(previous) = &self.active_worktree {
            let draft = std::mem::take(&mut self.commit_draft);
            if draft.revision != 0 || !draft.message.is_empty() || draft.amend {
                self.parked_commit_drafts
                    .insert(previous.canonical_path.clone(), draft);
            }
        }
        self.commit_draft = next
            .as_ref()
            .and_then(|key| self.parked_commit_drafts.remove(&key.canonical_path))
            .unwrap_or_default();
        self.switch_worktree_view(next.as_ref());
        self.active_worktree = next;
        self.publish = None;
        self.pull_choice = None;
        self.discard = None;
        // A confirmation names the worktree it was raised for, so it never
        // carries to another one, where it would act on what is not shown.
        self.git_confirmation = None;
        self.change_selection = None;
        true
    }

    /// Parks how the panel shows the worktree it is leaving, and shows `next`
    /// as it was left.
    fn switch_worktree_view(&mut self, next: Option<&ActiveWorktreeKey>) {
        let mut left = std::mem::take(&mut self.worktree_view);
        // A tab picked from a read is picked again from the next one.
        if !left.changes_tab_chosen {
            left.changes_tab = ChangesTab::default();
            left.changes_tab_settled = false;
        }
        if let Some(previous) = &self.active_worktree
            && left != WorktreeView::default()
        {
            if self.parked_views.len() == PARKED_VIEWS {
                self.parked_views.pop_front();
            }
            self.parked_views
                .push_back((previous.canonical_path.clone(), left));
        }
        if let Some(next) = next
            && let Some(index) = self
                .parked_views
                .iter()
                .position(|(path, _)| *path == next.canonical_path)
            && let Some((_, view)) = self.parked_views.remove(index)
        {
            self.worktree_view = view;
        }
    }

    /// The Git view chosen for the panel, or picked for it.
    ///
    /// Public because showing `History` is the only request that view makes:
    /// see [`Self::shows_history`].
    pub fn changes_tab(&self) -> ChangesTab {
        self.worktree_view.changes_tab
    }

    /// Whether the panel shows `source` as History, chosen or in place of a
    /// Branch view it isn't offered.
    pub fn shows_history(&self, source: &SourceControlModel) -> bool {
        PanelView::Git(self.worktree_view.changes_tab).shown(source)
            == PanelView::Git(ChangesTab::History)
    }

    /// Picks the Git view for a worktree the panel has just bound, once its
    /// first read is in: Changes when it has uncommitted changes, otherwise
    /// Branch, since an empty Changes view has nothing to show. It picks
    /// once per binding and never over the user's choice, so a view does
    /// not switch under the reader as files change.
    pub fn settle_changes_tab(&mut self, source: &SourceControlModel) {
        if self.worktree_view.changes_tab_settled
            || !matches!(source.data_state, SidebarDataState::Ready)
            || self.active_worktree.as_ref() != Some(&source.key)
        {
            return;
        }
        self.worktree_view.changes_tab_settled = true;
        // An operation in progress is shown in Changes, even one whose
        // resolution left nothing to list.
        self.worktree_view.changes_tab =
            if source.has_uncommitted_changes() || source.operation.is_some() {
                ChangesTab::Changes
            } else {
                ChangesTab::Branch
            };
    }

    /// Moves off a Branch view this picked itself once it has nothing to show
    /// and there are uncommitted changes: an agent's first edits in a new
    /// worktree. A view with rows, or one the user chose, stays. Call it
    /// once the branch comparison is known: a model just read has none yet.
    pub fn leave_empty_branch(&mut self, source: &SourceControlModel) {
        if !self.worktree_view.changes_tab_chosen
            && self.worktree_view.changes_tab == ChangesTab::Branch
            && self.active_worktree.as_ref() == Some(&source.key)
            && source.has_uncommitted_changes()
            && match &source.branch_changes {
                BranchChanges::Ready(branch) => branch.listed().next().is_none(),
                BranchChanges::Unavailable(_) | BranchChanges::OnBase => true,
                BranchChanges::Loading(_) | BranchChanges::Error { .. } => false,
            }
        {
            self.worktree_view.changes_tab = ChangesTab::Changes;
        }
    }

    /// Whether one change group is disclosed.
    ///
    /// Public because `Untracked` gates what the snapshot reads: a collapsed
    /// group is not worth the untracked walk, so the application reloads when
    /// this changes.
    pub fn section_expanded(&self, section: PanelSection) -> bool {
        self.worktree_view.toggled_sections.contains(&section) != section.expanded_by_default()
    }

    pub fn select_checkout_row(&mut self, row: SelectionRow) {
        let selection = match row {
            SelectionRow::Project(id) => Some(SidebarSelection::Project(id)),
            SelectionRow::Worktree(project_id, worktree_id) => Some(SidebarSelection::Worktree {
                project_id,
                worktree_id,
            }),
            _ => return,
        };
        if self.nav.selection != selection {
            self.nav.selection = selection;
        }
    }

    pub fn bot_mode(&self) -> bool {
        self.nav.bot_mode
    }

    pub fn set_bot_mode(&mut self, active: bool) {
        if self.nav.bot_mode != active {
            let nav = &mut *self.nav;
            nav.bot_mode = active;
            if !active {
                nav.bot_query.clear();
                nav.bot_search_open = false;
            }
        }
    }

    /// Whether what is typed in the sidebar is looked for among the bots.
    pub fn searches_bots(&self) -> bool {
        let nav = &self.nav;
        if nav.bot_mode {
            !nav.bot_query.trim().is_empty()
        } else {
            nav.controls_expanded && !nav.query.trim().is_empty()
        }
    }

    /// Whether Bot Mode shows its filter.
    pub fn bot_search_open(&self) -> bool {
        self.nav.bot_search_open
    }

    pub fn project_expanded(&self, project: ProjectId) -> bool {
        self.nav.project_expanded(project)
    }

    /// Applies only local, pure presentation transitions. Commands such as
    /// opening a worktree, staging, or pushing remain for the application.
    pub fn apply(&mut self, action: &SidebarAction) {
        match action {
            SidebarAction::SearchChanged(query) => {
                // A search lists its matches as they are, not as they were.
                self.release_rows();
                if self.nav.query != *query {
                    self.nav.query.clone_from(query);
                }
            }
            SidebarAction::SetFilter(filter) => self.set_filter(*filter),
            SidebarAction::HideReadAttention => {
                // Asked for by the pointer resting on the list: the rows
                // it hides go now.
                self.release_rows();
                if !self.nav.retained_attention.is_empty() {
                    self.nav.retained_attention.clear();
                }
            }
            // Taking a hold needs the model; see `hover_list`.
            SidebarAction::ListHover(over) => {
                if !over {
                    self.release_rows();
                }
            }
            SidebarAction::ToggleInProgress => {
                if !self.nav.in_progress_open {
                    self.unfold_in_progress();
                } else {
                    self.in_progress_fold_pending = true;
                    self.fold_in_progress();
                }
            }
            SidebarAction::EnterBotMode => {
                self.release_rows();
                if !self.nav.bot_mode {
                    self.nav.bot_mode = true;
                }
            }
            SidebarAction::ExitBotMode => {
                self.release_rows();
                if self.nav.bot_mode {
                    let nav = &mut *self.nav;
                    nav.bot_mode = false;
                    nav.bot_query.clear();
                    nav.bot_search_open = false;
                }
            }
            SidebarAction::ToggleBotsSection => {
                self.nav.bots_collapsed = !self.nav.bots_collapsed;
            }
            SidebarAction::BotSearchChanged(query) => {
                if self.nav.bot_query != *query {
                    self.nav.bot_query.clone_from(query);
                }
            }
            SidebarAction::Bots(BotsAction::ToggleSearch) => {
                let nav = &mut *self.nav;
                nav.bot_search_open = !nav.bot_search_open;
                nav.bot_query.clear();
            }
            SidebarAction::ToggleControls => {
                self.release_rows();
                let nav = &mut *self.nav;
                nav.controls_expanded = !nav.controls_expanded;
                // Hiding the search controls ends the search: a query nobody
                // can see would keep hiding rows.
                if !nav.controls_expanded {
                    nav.query.clear();
                }
            }
            SidebarAction::CloseControls => {
                self.release_rows();
                if self.nav.controls_expanded || !self.nav.query.is_empty() {
                    let nav = &mut *self.nav;
                    nav.controls_expanded = false;
                    nav.query.clear();
                }
            }
            SidebarAction::ToggleWorktrees(project_id) => {
                toggle_membership(&mut self.nav.expanded_worktree_groups, *project_id);
            }
            SidebarAction::SetWorktreeDisplay { project_id, mode } => {
                if let Some(mode) = mode {
                    if self.nav.worktree_display_overrides.get(project_id) != Some(mode) {
                        self.nav
                            .worktree_display_overrides
                            .insert(*project_id, *mode);
                    }
                } else if self.nav.worktree_display_overrides.contains_key(project_id) {
                    self.nav.worktree_display_overrides.remove(project_id);
                }
            }
            SidebarAction::ToggleProject(project_id) => {
                toggle_membership(&mut self.nav.collapsed_projects, *project_id);
            }
            SidebarAction::OpenRepository { project_id, .. }
            | SidebarAction::BrowsePullRequests { project_id } => {
                self.select_checkout_row(SelectionRow::Project(*project_id));
            }
            SidebarAction::OpenWorktree {
                project_id,
                worktree_id,
                ..
            } => {
                self.select_checkout_row(SelectionRow::Worktree(*project_id, *worktree_id));
            }
            SidebarAction::OpenPullRequest {
                project_id, number, ..
            } => {
                let selection = Some(SidebarSelection::PullRequest {
                    project_id: *project_id,
                    number: *number,
                });
                if self.nav.selection != selection {
                    self.nav.selection = selection;
                }
            }
            SidebarAction::ToggleSection { section, .. } => {
                toggle_membership(&mut self.worktree_view.toggled_sections, *section);
            }
            SidebarAction::ToggleSourceControlPanel { .. } => self.panel_open = !self.panel_open,
            SidebarAction::FilesPage { page, .. } => self.worktree_view.files_page = *page,
            SidebarAction::FilesQueryChanged { query, .. } => {
                self.worktree_view.files_page = 0;
                self.worktree_view.files_query.clone_from(query);
                self.worktree_view.files_filter_open = true;
            }
            SidebarAction::ToggleFilesFilter { .. } => {
                self.worktree_view.files_page = 0;
                self.worktree_view.files_filter_open = !self.worktree_view.files_filter_open;
                if !self.worktree_view.files_filter_open {
                    self.worktree_view.files_query.clear();
                }
            }
            SidebarAction::SetChangeListMode { mode, .. } => {
                self.change_list_mode = *mode;
                self.change_list_mode_chosen = true;
            }
            SidebarAction::SetChangesTab { tab, .. } => {
                self.worktree_view.changes_tab = *tab;
                self.worktree_view.changes_tab_settled = true;
                self.worktree_view.changes_tab_chosen = true;
            }
            SidebarAction::SetWorktreePanel { .. } => {}
            SidebarAction::ToggleDirectory { path, .. } => {
                if !self.worktree_view.expanded_directories.remove(path) {
                    self.worktree_view.expanded_directories.insert(path.clone());
                }
            }
            SidebarAction::ToggleChangeDirectory {
                scope,
                path,
                innermost,
                ..
            } => {
                let collapsed = self
                    .worktree_view
                    .collapsed_change_directories
                    .entry(*scope)
                    .or_default();
                toggle_folded(collapsed, path, innermost);
            }
            SidebarAction::OpenFile { key, path } => self.select_opened(key, path, None),
            SidebarAction::OpenChange { key, path, area } => {
                let basis = if *area == ChangeArea::Staged {
                    DiffBasis::HeadToIndex
                } else {
                    DiffBasis::IndexToWorktree
                };
                self.select_opened(key, path, Some(basis));
            }
            SidebarAction::OpenBranchFile {
                key,
                path,
                base_ref,
                head,
                merge_base,
                ..
            } => {
                let basis = DiffBasis::MergeBaseToHead {
                    base_ref: base_ref.clone(),
                    head: head.clone(),
                    merge_base: merge_base.clone(),
                };
                self.select_opened(key, path, Some(basis));
            }
            SidebarAction::OpenCommitFile { key, oid, path } => {
                let basis = DiffBasis::CommitToParent {
                    oid: oid.clone(),
                    parent: None,
                };
                self.select_opened(key, path, Some(basis));
            }
            SidebarAction::CommitMessageChanged { key, message } => {
                self.fill_commit_draft_for(key, message);
            }
            SidebarAction::CommitSubjectEditorCursor { key, cursor } => {
                self.commit_draft_mut_for(key)
                    .subject_composer
                    .0
                    .move_to(*cursor);
            }
            SidebarAction::CommitEditorCursor { key, cursor } => {
                self.commit_draft_mut_for(key).composer.0.move_to(*cursor);
            }
            SidebarAction::CommitSubjectEditorAction { key, action } => {
                self.commit_draft_mut_for(key)
                    .subject_composer
                    .0
                    .perform(action.clone());
                if action.is_edit() {
                    self.revise_commit_draft_for(key);
                    let draft = self.commit_draft_mut_for(key);
                    let text = draft.subject_composer.0.text();
                    draft.subject = text.lines().collect::<Vec<_>>().join(" ");
                    if text.trim_end_matches('\n').contains('\n') {
                        // A pasted message stays a single subject line.
                        draft.subject_composer = CommitComposer(
                            cosmic::iced::widget::text_editor::Content::with_text(&draft.subject),
                        );
                    }
                    draft.message =
                        compose_commit_message(&draft.subject, &draft.composer.0.text());
                }
            }
            SidebarAction::CommitEditorAction { key, action } => {
                self.commit_draft_mut_for(key)
                    .composer
                    .0
                    .perform(action.clone());
                if action.is_edit() {
                    self.revise_commit_draft_for(key);
                    let draft = self.commit_draft_mut_for(key);
                    draft.message =
                        compose_commit_message(&draft.subject, &draft.composer.0.text());
                }
            }
            SidebarAction::AmendChanged { key, amend } => {
                if self.commit_draft_for(key).amend != *amend {
                    if !*amend {
                        self.drop_amended_message(key);
                    }
                    self.revise_commit_draft_for(key);
                    self.commit_draft_mut_for(key).amend = *amend;
                }
            }
            SidebarAction::AmendedMessageRead { key, head, message } => {
                let draft = self.commit_draft_for(key);
                let wanted = draft.amend
                    && draft.message.is_empty()
                    && draft
                        .amended
                        .as_ref()
                        .is_some_and(|amended| amended.head == *head && amended.revision.is_none());
                match message {
                    Some(message) if wanted => {
                        self.fill_commit_draft_for(key, message);
                        let draft = self.commit_draft_mut_for(key);
                        draft.amended = Some(AmendedCommit {
                            head: head.clone(),
                            revision: Some(draft.revision),
                            unread: false,
                        });
                    }
                    // The next read of the worktree asks for it again.
                    None if wanted => {
                        if let Some(amended) = &mut self.commit_draft_mut_for(key).amended {
                            amended.unread = true;
                        }
                    }
                    _ => {}
                }
            }
            SidebarAction::ClearPickedChanges { key } => {
                self.change_selection
                    .take_if(|selection| selection.is_in(key));
            }
            SidebarAction::RequestDiscard { key, request } => {
                self.discard = Some(DiscardConfirmation {
                    key: key.clone(),
                    request: request.clone(),
                });
            }
            SidebarAction::ConfirmDiscard { .. } | SidebarAction::CancelDiscard => {
                self.discard = None;
            }
            SidebarAction::DismissDiscardUndo { key, recovery } => {
                if let Some(undos) = self.discard_undos.get_mut(key) {
                    undos.retain(|undo| undo.recovery != *recovery);
                }
                if let Some(stranded) = self.stranded_discards.get_mut(key) {
                    stranded.retain(|stranded| stranded.saved.recovery != *recovery);
                }
            }
            SidebarAction::RequestStageConflictMarkers {
                key,
                selection,
                paths,
            } => {
                // Raised after a task finishes, which may be after the panel
                // moved to another worktree; there it would ask about one
                // the user is not looking at.
                if !self.is_active_worktree(key) {
                    return;
                }
                self.git_confirmation = Some(GitConfirmation::StageConflictMarkers {
                    key: key.clone(),
                    selection: selection.clone(),
                    paths: paths.clone(),
                });
            }
            SidebarAction::RequestAbortOperation {
                key,
                kind,
                extra_changed_files,
            } => {
                if !self.is_active_worktree(key) {
                    return;
                }
                self.git_confirmation = Some(GitConfirmation::AbortOperation {
                    key: key.clone(),
                    kind: *kind,
                    extra_changed_files: *extra_changed_files,
                });
            }
            SidebarAction::StashesRead { key, stashes } => {
                if let Some(stashes) = stashes {
                    if let Some(expanded) = self.expanded_stash.get(key)
                        && !stashes.iter().any(|stash| stash.oid == expanded.oid)
                    {
                        self.expanded_stash.remove(key);
                    }
                    self.stashes.insert(key.clone(), stashes.clone());
                }
            }
            SidebarAction::ToggleStash { key, stash } => {
                if self
                    .expanded_stash
                    .get(key)
                    .is_some_and(|open| open.oid == stash.oid)
                {
                    self.expanded_stash.remove(key);
                } else {
                    self.expanded_stash.insert(
                        key.clone(),
                        StashFiles {
                            oid: stash.oid.clone(),
                            result: None,
                        },
                    );
                }
            }
            SidebarAction::StashFilesRead { key, oid, result } => {
                if let Some(open) = self.expanded_stash.get_mut(key)
                    && open.oid == *oid
                    && open.result.is_none()
                {
                    open.result = Some(result.clone());
                }
            }
            SidebarAction::OpenStashFile { .. } => {}
            // Its new row shows where the changes went.
            SidebarAction::Stash { .. } => {
                self.worktree_view
                    .toggled_sections
                    .insert(PanelSection::Stashes);
            }
            SidebarAction::RequestDropStash { key, stash } => {
                if !self.is_active_worktree(key) {
                    return;
                }
                self.git_confirmation = Some(GitConfirmation::DropStash {
                    key: key.clone(),
                    stash: stash.clone(),
                });
            }
            SidebarAction::ConfirmStageConflictMarkers { .. }
            | SidebarAction::ConfirmAbortOperation { .. }
            | SidebarAction::ConfirmDropStash { .. }
            | SidebarAction::CancelGitConfirmation => {
                self.git_confirmation = None;
            }
            SidebarAction::OpenPublish {
                key,
                branch,
                remotes,
            } => {
                self.publish = Some(PublishDraft::new(key.clone(), branch.clone(), remotes));
            }
            SidebarAction::PublishRemoteChanged { remote, .. } => {
                if let Some(publish) = self.publish.as_mut() {
                    publish.remote.clone_from(remote);
                }
            }
            SidebarAction::PublishBranchChanged { remote_branch, .. } => {
                if let Some(publish) = self.publish.as_mut() {
                    publish.remote_branch.clone_from(remote_branch);
                }
            }
            SidebarAction::ToggleGitOutput { .. } => {
                self.git_output_shown = !self.git_output_shown;
            }
            SidebarAction::ToggleProjectErrorDetails(project_id) => {
                let nav = &mut *self.nav;
                if !nav.expanded_error_details.remove(project_id) {
                    nav.expanded_error_details.insert(*project_id);
                }
            }
            SidebarAction::ToggleUnavailableErrorDetails(repository) => {
                let nav = &mut *self.nav;
                if !nav.expanded_unavailable_details.remove(repository) {
                    nav.expanded_unavailable_details.insert(repository.clone());
                }
            }
            SidebarAction::CancelPublish { .. } | SidebarAction::Push { .. } => self.publish = None,
            SidebarAction::TogglePullChoice { key } => {
                self.pull_choice = match self.pull_choice.take() {
                    Some(shown) if shown == *key => None,
                    _ => Some(key.clone()),
                };
            }
            SidebarAction::Pull { .. } => self.pull_choice = None,
            SidebarAction::ToggleCheckouts
            | SidebarAction::CancelMutation { .. }
            | SidebarAction::Fetch { .. }
            | SidebarAction::RestoreStash { .. }
            | SidebarAction::CopyGitOutput { .. }
            | SidebarAction::CopyCommand { .. }
            | SidebarAction::OpenRepositoryPicker
            | SidebarAction::ActivateRow(_)
            | SidebarAction::ActivatePaletteWorkspace(_)
            | SidebarAction::ReviewRequest { .. }
            | SidebarAction::CancelWorktreeOperation(_)
            | SidebarAction::DismissWorktreeOperation(_)
            | SidebarAction::EditWorktreeOperation(_)
            | SidebarAction::RetryWorktreeOperation(_)
            | SidebarAction::RetryWorktreeDeletion { .. }
            | SidebarAction::RetryChannelDeletion { .. }
            | SidebarAction::DismissWorktreeDeletion { .. }
            | SidebarAction::DismissChannelDeletion { .. }
            | SidebarAction::ProjectCommand { .. }
            | SidebarAction::OpenFileInEditor { .. }
            | SidebarAction::FileCommand { .. }
            | SidebarAction::NewEntry { .. }
            | SidebarAction::NewWorktree { .. }
            | SidebarAction::NewChannel { .. }
            | SidebarAction::OpenChannel { .. }
            | SidebarAction::OpenCard { .. }
            | SidebarAction::OpenInNewSlot(_)
            | SidebarAction::OpenPaletteResultInNewSlot(_)
            | SidebarAction::DeleteChannel { .. }
            | SidebarAction::ReorderMember { .. }
            | SidebarAction::ReorderProject { .. }
            | SidebarAction::DragWindow
            | SidebarAction::MaximizeWindow
            | SidebarAction::WindowMenu
            | SidebarAction::Refresh
            | SidebarAction::RefreshProject { .. }
            | SidebarAction::RetryUnavailableProject(_)
            | SidebarAction::RemoveUnavailableProject(_)
            | SidebarAction::CloseProjectPanes { .. }
            | SidebarAction::RefreshWorktree { .. }
            | SidebarAction::CreatePullRequest { .. }
            | SidebarAction::OpenSettings
            | SidebarAction::Bots(_)
            | SidebarAction::NextDecision
            | SidebarAction::NextFailed
            | SidebarAction::Stage { .. }
            | SidebarAction::ContinueOperation { .. }
            | SidebarAction::SkipOperation { .. }
            | SidebarAction::UndoDiscard { .. }
            | SidebarAction::ChangeGroup { .. }
            | SidebarAction::SelectChanges { .. }
            | SidebarAction::ChangePicked { .. }
            | SidebarAction::Unstage { .. }
            | SidebarAction::Commit { .. }
            | SidebarAction::CommitAll { .. }
            | SidebarAction::OpenCommit { .. }
            | SidebarAction::CommitCommand { .. }
            | SidebarAction::CloseCommit { .. }
            | SidebarAction::ShowMoreCommitFiles { .. }
            | SidebarAction::LoadMoreHistory { .. }
            | SidebarAction::Resize { .. }
            | SidebarAction::ResizeFinished
            | SidebarAction::SelectRows { .. }
            | SidebarAction::NavigateRow { .. }
            | SidebarAction::OpenProjectPage(_)
            | SidebarAction::FocusProjectGrip(_)
            | SidebarAction::OpenFirstSearchResult
            | SidebarAction::FocusFirstSearchResult
            | SidebarAction::ScrollProjects(_)
            | SidebarAction::ToggleProjects
            | SidebarAction::SetProjectsCollapsed(_)
            | SidebarAction::RenameChannel(_)
            | SidebarAction::NewChannelChat(_)
            | SidebarAction::NewChannelTerminal(_)
            | SidebarAction::MarkChannelRead(_)
            | SidebarAction::ReopenTabs(_)
            | SidebarAction::MarkWorktreeRead(..)
            | SidebarAction::MarkAllRead
            | SidebarAction::MarkDone(_)
            | SidebarAction::DeleteRow(_)
            | SidebarAction::DeleteSelectedRows
            | SidebarAction::ClearRowSelection
            | SidebarAction::OpenBot(_)
            | SidebarAction::TogglePinBot { .. }
            | SidebarAction::NewBot { .. }
            | SidebarAction::AddBuiltinBot(_) => {}
        }
    }

    /// Collapses any open technical-error details disclosure for `project_id`.
    pub fn clear_project_error_details(&mut self, project_id: ProjectId) {
        // Checked first, as a mutable borrow counts as a change to the list.
        if self.nav.expanded_error_details.contains(&project_id) {
            self.nav.expanded_error_details.remove(&project_id);
        }
    }
}
