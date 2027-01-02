//! A bot is a place in the window, as a channel is: it has a strip of its
//! own, which the window goes to and leaves with the machinery that channels
//! and worktrees use, and which is stored as theirs are.
//!
//! The daemon gives a bot that runs in a project a channel for its runs, and
//! that channel is the bot's place. A bot without one, because it has no
//! project or hasn't run yet, has a strip named by its folder, `bots/<id>`,
//! where the chats of a bot without a project work anyway. A released version
//! reads both: the first is a channel, the second a folder outside every
//! project. What concerns every bot (the history of all runs, the saved
//! commands, a bot being made) has the strip `bots`.
//!
//! One page serves every bot, so its pane goes to the bot it shows.

use std::sync::LazyLock;

use super::*;
use crate::automation_ui::Action;
use crate::model::ChannelId;
use uuid::Uuid;

#[cfg(test)]
pub(super) mod tests;

/// The folder the strips of bots are named under. It names them the same
/// whichever device the window works with.
static ROOT: LazyLock<PathBuf> = LazyLock::new(|| {
    let data = crate::instance::project_dirs()
        .map(|dirs| dirs.data_dir().to_path_buf())
        .unwrap_or_default();
    std::fs::canonicalize(&data).unwrap_or(data).join("bots")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum BotPlace {
    Bot(Uuid),
    /// What concerns every bot.
    Shared,
}

impl BotPlace {
    /// The place whose strip is stored under `path`.
    pub(super) fn at(path: &Path) -> Option<Self> {
        if path == ROOT.as_path() {
            Some(Self::Shared)
        } else {
            crate::automations::folder_bot(path).map(Self::Bot)
        }
    }

    /// What the place's strip is stored under.
    pub(super) fn strip(self) -> PathBuf {
        match self {
            Self::Bot(id) => ROOT.join(id.to_string()),
            Self::Shared => ROOT.clone(),
        }
    }
}

/// What the chats in a bot's place have to say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct News {
    chats: crate::sidebar::AttentionSummary,
    /// What they left running, in words.
    running: Option<String>,
}

/// O(1) lookup tables derived from `automation_ui.summaries()`, refreshed only
/// when `automation_ui.summaries_revision()` advances.
#[derive(Debug, Default)]
struct SummariesIndex {
    revision: Option<u64>,
    /// First index in `automation_ui.summaries()` for each bot ID.
    by_id: HashMap<Uuid, usize>,
    /// First bot claiming each channel as its own (`row.own_channel`).
    own_channel_to_bot: HashMap<ChannelId, Uuid>,
}

#[derive(Debug, Default)]
pub(super) struct State {
    /// Where the window was when the last update ended.
    shown: Option<BotPlace>,
    /// Whether that place has shown what it starts with.
    settled: bool,
    /// Whether nothing but the page was there.
    only_page: bool,
    /// The bot whose page is there because nothing else is, as an empty
    /// channel shows its start. A chat asked for there takes its place.
    stands_in: Option<Uuid>,
    /// The bot whose chat was asked for last, by choosing the bot or running
    /// it, rather than one that a schedule began.
    asked_chat: Option<Uuid>,
    /// Whether the person came to what concerns every bot to make one, from
    /// elsewhere, where giving that up returns them.
    came_to_make: bool,
    /// Whether the list was asked for to know if the place's bot is there.
    asked_list: bool,
    /// The bot that each chat found in the history of runs belongs to. Only
    /// its run says so once its agent is gone.
    pub(super) runs: HashMap<CardId, Uuid>,
    /// The channels that are bots' places, as the sidebar was last told.
    channels: HashSet<ChannelId>,
    /// What the chats in the bots' places have to say, as the sidebar was
    /// last told.
    news: HashMap<Uuid, News>,
    /// The model whose newest runs were last filed with their bots.
    filed: Option<(Uuid, u64)>,
    /// The run last opened in its bot's place, and the bot; see
    /// [`Cagents::unread_run_here`].
    unread_run: Option<(crate::model::RunId, Uuid)>,
    /// Cached lookup tables over `automation_ui.summaries()`.
    summaries_index: std::cell::RefCell<SummariesIndex>,
}

impl State {
    fn summaries_index(
        &self,
        automation_ui: &crate::automation_ui::State,
    ) -> std::cell::Ref<'_, SummariesIndex> {
        let revision = automation_ui.summaries_revision();
        let stale = self.summaries_index.borrow().revision != Some(revision);
        if stale {
            let summaries = automation_ui.summaries();
            let mut by_id = HashMap::with_capacity(summaries.len());
            let mut own_channel_to_bot = HashMap::new();
            for (index, row) in summaries.iter().enumerate() {
                by_id.entry(row.id).or_insert(index);
                if row.own_channel
                    && let Some(channel) = row.channel
                {
                    own_channel_to_bot.entry(channel).or_insert(row.id);
                }
            }
            *self.summaries_index.borrow_mut() = SummariesIndex {
                revision: Some(revision),
                by_id,
                own_channel_to_bot,
            };
        }
        self.summaries_index.borrow()
    }

    pub(super) fn news(&self, bot: Uuid) -> crate::sidebar::AttentionSummary {
        self.news
            .get(&bot)
            .map(|news| news.chats)
            .unwrap_or_default()
    }

    /// What the chats in `bot`'s place left running, in words.
    pub(super) fn running(&self, bot: Uuid) -> Option<&str> {
        self.news.get(&bot)?.running.as_deref()
    }
}

impl Cagents {
    pub(super) fn bot_summary(&self, id: Uuid) -> Option<&crate::automations::Summary> {
        let index = self
            .bot_places
            .summaries_index(&self.automation_ui)
            .by_id
            .get(&id)
            .copied()?;
        self.automation_ui.summaries().get(index)
    }

    /// What the bot `id` is called, if it is listed and its name says anything.
    pub(super) fn bot_name(&self, id: Uuid) -> Option<&str> {
        self.bot_summary(id)
            .map(|row| row.name.trim())
            .filter(|name| crate::names::normalize_card_name(name).is_some())
    }

    /// What the daemon calls `agent`, if that names it. An earlier daemon
    /// calls one by the line cagents heads a permission request with.
    pub(super) fn agent_name_label(&self, agent: crate::model::AgentId) -> Option<&str> {
        self.chrome_ui
            .agent_labels
            .get(&agent)
            .map(String::as_str)
            .filter(|label| {
                !crate::agent_execution::mailbox::opens_with_heading(label)
                    && crate::names::normalize_card_name(label).is_some()
            })
    }

    /// [`Self::bot_name`] of the bot whose own folder `directory` is.
    pub(super) fn folder_bot_name(&self, directory: &Path) -> Option<&str> {
        self.bot_name(crate::automations::folder_bot(directory)?)
    }

    /// Whether `id` is a live, non-checkout channel in a loaded project that is
    /// not being deleted.
    fn valid_own_channel(&self, id: ChannelId) -> bool {
        !self.channel_ui.is_deleting(id)
            && self.durable.channels.iter().any(|channel| {
                channel.id == id
                    && channel.checkout.is_none()
                    && self.sidebar_model.project(channel.project_id).is_some()
            })
    }

    /// The channel that is `row`'s place: the one made for its runs. One the
    /// person chose for them, or a worktree's, stays an ordinary channel.
    fn own_channel(&self, row: &crate::automations::Summary) -> Option<ChannelId> {
        let id = row.channel.filter(|_| row.own_channel)?;
        self.valid_own_channel(id).then_some(id)
    }

    pub(super) fn bot_channel(&self, bot: Uuid) -> Option<ChannelId> {
        self.own_channel(self.bot_summary(bot)?)
    }

    /// The bot whose place `channel` is.
    pub(super) fn channel_bot(&self, channel: ChannelId) -> Option<Uuid> {
        let bot = self
            .bot_places
            .summaries_index(&self.automation_ui)
            .own_channel_to_bot
            .get(&channel)
            .copied()?;
        self.valid_own_channel(channel).then_some(bot)
    }

    /// The channels that are bots' places. The sidebar lists their bots.
    pub(super) fn bot_channels(&self) -> HashSet<ChannelId> {
        let index = self.bot_places.summaries_index(&self.automation_ui);
        if index.own_channel_to_bot.is_empty() {
            return HashSet::new();
        }
        self.durable
            .channels
            .iter()
            .filter(|channel| {
                index.own_channel_to_bot.contains_key(&channel.id)
                    && channel.checkout.is_none()
                    && self.sidebar_model.project(channel.project_id).is_some()
                    && !self.channel_ui.is_deleting(channel.id)
            })
            .map(|channel| channel.id)
            .collect()
    }

    /// The channel the person chose for the runs of `bot`, where they are.
    pub(super) fn chosen_channel(&self, bot: Uuid) -> Option<ChannelId> {
        let row = self.bot_summary(bot).filter(|row| !row.own_channel)?;
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| Some(channel.id) == row.channel)?;
        (self.sidebar_model.project(channel.project_id).is_some()
            && !self.channel_ui.is_deleting(channel.id))
        .then_some(channel.id)
    }

    /// Whether `bot` was removed, as far as the list says.
    fn bot_is_gone(&self, bot: Uuid) -> bool {
        self.automation_ui.list_known()
            && self.automation_ui.list_failure().is_none()
            && !self.automation_ui.lists_more()
            && self.bot_summary(bot).is_none()
            && self.automation_ui.page_bot() != Some(bot)
    }

    /// Whether `card` shows a run of `bot`: not just any chat or terminal in
    /// its folder, which a person can open too.
    fn shows_run_of(&self, card: CardId, bot: Uuid) -> bool {
        self.automation_for_card(card) == Some(bot)
            || self.bot_places.runs.get(&card) == Some(&bot)
            || self
                .bot_summary(bot)
                .and_then(|row| row.reuse_agent)
                .is_some_and(|agent| agent.as_uuid() == card.as_uuid())
    }

    /// The channels that no list of a project's channels shows.
    pub(super) fn unlisted_channels(&self) -> HashSet<ChannelId> {
        let mut channels = self.internal_channels();
        channels.extend(self.bot_channels());
        channels
    }

    /// The bots' place that the window shows, if it shows one. The workspace
    /// has slots from anywhere, and is none.
    pub(super) fn shown_bot_place(&self) -> Option<BotPlace> {
        if self.slots_shown() {
            return None;
        }
        match self.durable.active_channel {
            Some(channel) => self.channel_bot(channel).map(BotPlace::Bot),
            None => self.active_workspace.as_deref().and_then(BotPlace::at),
        }
    }

    /// The bot whose place `card` is in.
    pub(super) fn card_bot_place(&self, card: CardId) -> Option<Uuid> {
        if let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
        {
            return self.channel_bot(channel.id);
        }
        match BotPlace::at(self.durable.card_scopes.get(&card)?)? {
            BotPlace::Bot(id) => Some(id),
            BotPlace::Shared => None,
        }
    }

    /// Goes to `place`, which the window finds as it was left.
    pub(super) fn show_bot_place(&mut self, place: BotPlace) -> Task<Message> {
        // The workspace stays, and what is opened goes in its marked slot.
        if self.slots_shown() || self.shown_bot_place() == Some(place) {
            return Task::none();
        }
        // Where they come from is where closing the page there leads.
        self.capture_workspace_history();
        if let BotPlace::Bot(id) = place
            && let Some(channel) = self.bot_channel(id)
        {
            return self.navigate_to_channel(channel);
        }
        self.show_bot_strip(place, DurableChange::Navigation)
    }

    /// Whether anything but the page is open in the place of `bot`.
    pub(super) fn bot_place_holds_panes(&self, bot: Uuid) -> bool {
        self.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && card.kind != CardKind::Automations
                && self.card_bot_place(card.id) == Some(bot)
        })
    }

    /// Shows the strip of `place`, which needs no folder to exist.
    pub(super) fn show_bot_strip(
        &mut self,
        place: BotPlace,
        change: DurableChange,
    ) -> Task<Message> {
        let strip = place.strip();
        self.known_worktree_roots.insert(strip.clone());
        self.refresh_worktree_owners(None);
        self.show_worktree_strip(strip, false, change, false)
    }

    /// The place of what the page shows.
    fn page_place(&self) -> BotPlace {
        self.automation_ui
            .page_bot()
            .filter(|&bot| !self.bot_is_gone(bot))
            .or_else(|| self.unread_run_here().map(|(_, bot)| bot))
            .map_or(BotPlace::Shared, BotPlace::Bot)
    }

    /// Opens the page of bots at `place`: beside what is there. With changes
    /// on it that going on would lose, it opens where those are, and whether
    /// to lose them is asked there.
    pub(super) fn open_bots_page(&mut self, place: BotPlace) -> Task<Message> {
        let place = if self.automation_ui.holds_unsaved() {
            self.page_place()
        } else {
            place
        };
        let shown = self.show_bot_place(place);
        self.bot_places.stands_in = match place {
            BotPlace::Bot(id) if !self.shows_beside_page() => Some(id),
            _ => None,
        };
        let page = self.open_utility_card(CardKind::Automations);
        Task::batch([shown, page])
    }

    /// Opens the page at `run`, in the place of `bot` if it is known. Otherwise
    /// the page opens among all bots, and goes to the bot once it has read the
    /// run, which says whose it is.
    pub(super) fn open_bot_run(
        &mut self,
        run: crate::model::RunId,
        bot: Option<Uuid>,
    ) -> Task<Message> {
        let bot = bot.filter(|&bot| !self.bot_is_gone(bot));
        let open = self.open_bots_page(bot.map_or(BotPlace::Shared, BotPlace::Bot));
        self.bot_places.unread_run = bot.map(|bot| (run, bot));
        let read = self.update_automation_ui(Action::InspectRun(run));
        Task::batch([open, read])
    }

    /// The run opened in the place on screen, and its bot, while the page
    /// hasn't read it and so can't say whose it is.
    fn unread_run_here(&self) -> Option<(crate::model::RunId, Uuid)> {
        self.bot_places.unread_run.filter(|&(run, bot)| {
            self.automation_ui.unread_run() == Some(run)
                && self.automation_ui.page_bot().is_none()
                && self.shown_bot_place() == Some(BotPlace::Bot(bot))
        })
    }

    /// Does what the person chose on the page. A run that couldn't be read is
    /// tried again where it was opened, unless the page went on to something
    /// else since.
    pub(super) fn act_on_bots_page(&mut self, action: Action) -> Task<Message> {
        if let Action::InspectRun(run) = action {
            let unread = self.unread_run_here().filter(|&(unread, _)| unread == run);
            return self.open_bot_run(run, unread.map(|(_, bot)| bot));
        }
        self.update_automation_ui(action)
    }

    /// Opens the page for a bot to be made on, or a file of them to be
    /// reviewed. Giving that up returns the person to where they were.
    pub(super) fn open_page_to_make(&mut self) -> Task<Message> {
        self.come_to_make();
        self.open_bots_page(BotPlace::Shared)
    }

    /// Notes, before the page opens for that, what the person comes to it for.
    pub(super) fn come_to_make(&mut self) {
        self.bot_places.came_to_make |= self.shown_bot_place() != Some(BotPlace::Shared);
    }

    /// The person went on to a page that stays, such as the run history.
    pub(super) fn stay_among_bots(&mut self) {
        self.bot_places.came_to_make = false;
    }

    /// Returns the person to where they came from, once they gave up what
    /// they came to make.
    pub(super) fn leave_what_was_made(&mut self) -> Option<Task<Message>> {
        if !std::mem::take(&mut self.bot_places.came_to_make)
            || self.slots_shown()
            || self.shown_bot_place() != Some(BotPlace::Shared)
            || self.shows_beside_page()
            || self.page_is_written_on()
        {
            return None;
        }
        self.leave_workspace()
    }

    /// Goes back to where the person was before the place on screen, which
    /// they are done with: `None` where there is nowhere to go.
    pub(super) fn leave_workspace(&mut self) -> Option<Task<Message>> {
        let here = self.active_workspace_destination();
        let action = self.workspace_before(here)?;
        let left = self.dispatch(Message::Sidebar(action));
        // It isn't gone back to when the next one is left in its turn.
        self.workspace_history
            .retain(|visited| Some(visited) != here);
        Some(left)
    }

    /// Leaves the place on screen, whose bot is gone. The page goes
    /// from its strip, which may be an ordinary channel's from now on.
    pub(super) fn leave_gone_bot(&mut self) -> Task<Message> {
        let taken = match self.utility_card(&CardKind::Automations) {
            Some(page) if self.page_is_here() => self.take_page_away(page),
            _ => Task::none(),
        };
        let left = match self.leave_workspace() {
            Some(left) => {
                if let Some(said) = self.automation_ui.take_notice() {
                    self.status = Some(TransientNotice::success(Raised::Asked, said));
                }
                left
            }
            None => self.open_bots_page(BotPlace::Shared),
        };
        Task::batch([taken, left])
    }

    fn page_is_here(&self) -> bool {
        self.utility_card(&CardKind::Automations)
            .is_some_and(|page| self.workspace.order().any(|card| card == page))
    }

    /// Whether the keyboard's pane is the page.
    pub(super) fn bots_page_is_focused(&self) -> bool {
        self.workspace.focused().is_some()
            && self.workspace.focused() == self.utility_card(&CardKind::Automations)
    }

    /// Whether the page has a form open, or a file of bots to choose from.
    /// Only the person takes it off those.
    fn page_is_written_on(&self) -> bool {
        self.automation_ui.has_draft() || self.automation_ui.reviews_import()
    }

    /// Whether the strip on screen holds anything but the page.
    pub(super) fn shows_beside_page(&self) -> bool {
        let page = self.utility_card(&CardKind::Automations);
        self.workspace.shown().any(|card| Some(card) != page)
    }

    /// Has the page give way in the place of bot `id`, on screen, to the chat
    /// it only stood in for, once that was asked for or was there when the
    /// person `arrived`. Beside anything else, such as a terminal they opened
    /// or a run that a schedule began, it stays.
    fn yield_page_to_chat(&mut self, id: Uuid, arrived: bool) -> Option<Task<Message>> {
        if self.bot_places.stands_in != Some(id) || !self.shows_beside_page() {
            return None;
        }
        let page = self
            .utility_card(&CardKind::Automations)
            .filter(|_| self.page_is_here())?;
        self.bot_places.stands_in = None;
        let asked = arrived || self.bot_places.asked_chat == Some(id);
        if !asked
            || self.page_is_written_on()
            || !self
                .workspace
                .shown()
                .any(|card| self.shows_run_of(card, id))
        {
            return None;
        }
        self.bot_places.asked_chat = None;
        Some(self.take_page_away(page))
    }

    /// The person asked for a chat of bot `id`, which may still be opening.
    pub(super) fn expect_bot_chat(&mut self, id: Uuid) {
        self.bot_places.asked_chat = Some(id);
    }

    /// The chat asked for of bot `id` doesn't come: its run was refused.
    pub(super) fn no_bot_chat_comes(&mut self, id: Uuid) {
        self.bot_places.asked_chat.take_if(|asked| *asked == id);
    }

    /// Takes the page out of the strip on screen. It keeps what it shows.
    fn take_page_away(&mut self, page: CardId) -> Task<Message> {
        self.file_utility_apart(page, BotPlace::Shared.strip());
        let removed = self.workspace.remove_cards(&HashSet::from([page]));
        self.apply_viewport(removed, true, DurableChange::Navigation)
    }

    /// Files utility pane `page` in `strip` alone, out of every other.
    pub(super) fn file_utility_apart(&mut self, page: CardId, strip: PathBuf) {
        let durable = Arc::make_mut(&mut self.durable);
        for channel in &mut durable.channels {
            channel.cards.retain(|card| *card != page);
            if channel.focused == Some(page) {
                channel.focused = channel.cards.first().copied();
            }
        }
        durable.card_scopes.insert(page, strip.clone());
        self.worktree_owners.insert(page, strip);
    }

    /// Goes with the page when it goes on to another bot, or to what concerns
    /// them all, so that it is never left in the place of a bot it doesn't
    /// show.
    pub(super) fn follow_bots_page(&mut self) -> Task<Message> {
        let (Some(shown), Some(page)) = (
            self.shown_bot_place(),
            self.utility_card(&CardKind::Automations),
        ) else {
            return Task::none();
        };
        if self.workspace.focused() != Some(page)
            || matches!(shown, BotPlace::Bot(id) if self.bot_is_gone(id))
        {
            return Task::none();
        }
        let place = self.page_place();
        if place == shown {
            return Task::none();
        }
        self.open_bots_page(place)
    }

    /// Goes with the page to the bot that an answer had it show, such as one
    /// just saved. What it couldn't read leaves it where it is.
    pub(super) fn follow_answered_page(&mut self) -> Task<Message> {
        if self.page_place() == BotPlace::Shared {
            return Task::none();
        }
        self.unasked(Self::follow_bots_page)
    }

    /// Puts panes from before bots were places where they belong. Each start
    /// looks again: an older version may have opened more, and one that is
    /// where it belongs is left alone.
    pub(super) fn settle_bot_panes(&mut self) {
        let mut moves = Vec::new();
        let mut page = None;
        for card in &self.durable.cards {
            if !card.existence.is_open() {
                continue;
            }
            let filed = self.durable.card_scopes.get(&card.id);
            let channeled = self
                .durable
                .channels
                .iter()
                .any(|channel| channel.cards.contains(&card.id));
            if card.kind == CardKind::Automations {
                if channeled || !filed.is_some_and(|scope| BotPlace::at(scope).is_some()) {
                    page = Some(card.id);
                }
            } else if matches!(card.kind, CardKind::Chat(_) | CardKind::Terminal(_))
                && let Some(bot) =
                    worktree_ui::card_directory(card).and_then(crate::automations::folder_bot)
            {
                let strip = BotPlace::Bot(bot).strip();
                if channeled || filed != Some(&strip) {
                    let unstarted =
                        matches!(&card.kind, CardKind::Chat(session) if session.is_unstarted());
                    moves.push((card.id, strip, unstarted));
                }
            }
        }
        if let Some(page) = page {
            self.file_utility_apart(page, BotPlace::Shared.strip());
        }
        for (card, strip, unstarted) in moves {
            // One kept in this window alone could no longer be started.
            if !unstarted {
                self.retain_local_pane(card);
            }
            let durable = Arc::make_mut(&mut self.durable);
            for channel in &mut durable.channels {
                channel.cards.retain(|member| *member != card);
                if channel.focused == Some(card) {
                    channel.focused = channel.cards.first().copied();
                }
            }
            durable
                .worktree_focus
                .retain(|path, focused| *focused != card || *path == strip);
            durable.card_scopes.insert(card, strip.clone());
            self.worktree_owners.insert(card, strip);
        }
    }

    /// Follows bots whose channel appeared, with their first run, or went:
    /// what was open in a bot's own strip goes to the channel, and the
    /// window with it. The sidebar's rows of channels are drawn again.
    pub(super) fn sync_bot_channels(&mut self) -> Task<Message> {
        self.bot_places.filed = None;
        let channels = self.bot_channels();
        self.sidebar_state.set_bot_places(
            self.automation_ui.summaries().iter().map(|row| row.id),
            channels.iter().copied(),
        );
        if channels == self.bot_places.channels {
            return Task::none();
        }
        self.bot_places.channels = channels;
        let shown = match self.active_workspace.as_deref().and_then(BotPlace::at) {
            Some(BotPlace::Bot(id))
                if self.durable.active_channel.is_none() && !self.slots_shown() =>
            {
                self.bot_channel(id)
            }
            _ => None,
        };
        let mut moves = Vec::new();
        for (card, scope) in &self.durable.card_scopes {
            if let Some(BotPlace::Bot(id)) = BotPlace::at(scope)
                && self
                    .durable
                    .channels
                    .iter()
                    .all(|channel| !channel.cards.contains(card))
                && let Some(channel) = self.bot_channel(id)
            {
                moves.push((*card, channel));
            }
        }
        if !moves.is_empty() {
            let durable = Arc::make_mut(&mut self.durable);
            // In the order they stand in.
            let order: HashMap<_, _> = durable
                .cards
                .iter()
                .enumerate()
                .map(|(at, card)| (card.id, at))
                .collect();
            moves.sort_by_key(|(card, _)| order.get(card).copied());
            for &(card, channel) in &moves {
                durable.card_scopes.remove(&card);
                self.worktree_owners.remove(&card);
                if let Some(channel) = durable.channels.iter_mut().find(|row| row.id == channel) {
                    channel.cards.push(card);
                    channel.focused.get_or_insert(card);
                }
            }
            // The channel's shared view lists none of them, which is no news.
            for (card, _) in moves {
                self.retain_local_pane(card);
            }
        }
        let shown = shown.map_or_else(Task::none, |channel| {
            self.unasked(|app| app.navigate_to_channel(channel))
        });
        self.refresh_sidebar_channels();
        shown
    }

    /// What the chats in each bot's place have to say, as a channel's row
    /// says it of the channel's. Few panes have anything to.
    fn bot_news(&self) -> HashMap<Uuid, News> {
        if self.automation_ui.summaries().is_empty() {
            return HashMap::new();
        }
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        for card_id in self.sidebar_state.attention_input_cards() {
            if !seen.insert(card_id) {
                continue;
            }
            let Some(index) = self.card_indices.position(&self.durable.cards, card_id) else {
                continue;
            };
            if !self.durable.cards[index].existence.is_open() {
                continue;
            }
            let summary = self.sidebar_state.card_attention(card_id);
            if summary != crate::sidebar::AttentionSummary::default() {
                candidates.push((index, card_id, summary));
            }
        }
        if candidates.is_empty() {
            return HashMap::new();
        }
        candidates.sort_unstable_by_key(|&(index, _, _)| index);
        // Resolve channel ownership for the few cards with attention in one
        // pass over `durable.channels` instead of one scan per card.
        let candidate_ids: HashSet<CardId> = candidates.iter().map(|&(_, id, _)| id).collect();
        let mut card_channel: HashMap<CardId, ChannelId> =
            HashMap::with_capacity(candidate_ids.len());
        for channel in &self.durable.channels {
            for &card_id in &channel.cards {
                if candidate_ids.contains(&card_id) {
                    card_channel.entry(card_id).or_insert(channel.id);
                }
            }
        }
        let mut news = HashMap::<_, News>::new();
        let mut now = None;
        for (_, card_id, summary) in candidates {
            let bot = match card_channel.get(&card_id).copied() {
                Some(channel) => self.channel_bot(channel),
                None => self
                    .durable
                    .card_scopes
                    .get(&card_id)
                    .and_then(|scope| BotPlace::at(scope))
                    .and_then(|place| match place {
                        BotPlace::Bot(id) => Some(id),
                        BotPlace::Shared => None,
                    }),
            };
            let Some(bot) = bot else {
                continue;
            };
            let news = news.entry(bot).or_default();
            news.chats.add(summary);
            if let Some((state, background)) = self.sidebar_state.card_background(card_id) {
                let now = *now.get_or_insert_with(|| crate::chat::now_ms().unwrap_or_default());
                let brief = background.brief(state, now);
                let brief = crate::hidden_text::shown_line(&brief);
                match &mut news.running {
                    Some(running) => {
                        running.push_str(" · ");
                        running.push_str(&brief);
                    }
                    none => *none = Some(brief.into_owned()),
                }
            }
        }
        news
    }

    /// Has the bots' rows say what the chats in their places have to.
    pub(super) fn sync_bot_news(&mut self) {
        if self.automation_ui.summaries().is_empty() {
            return;
        }
        let news = self.bot_news();
        if news != self.bot_places.news {
            self.bot_places.news = news;
            self.sync_sidebar_bots();
        }
    }

    /// Follows, at the end of an update, the runs that began and where the
    /// window is among the bots: an empty place shows its bot's page, and the
    /// page comes back beside the chat it was left beside.
    pub(super) fn sync_bot_place(&mut self) -> Task<Message> {
        let blocked = self.workspace.pending_close().is_some() || self.workspace_inputs_blocked();
        let runs = if blocked {
            Task::none()
        } else {
            self.file_newest_runs()
        };
        Task::batch([runs, self.sync_shown_bot_place(blocked)])
    }

    fn sync_shown_bot_place(&mut self, blocked: bool) -> Task<Message> {
        let shown = self.shown_bot_place();
        if shown != self.bot_places.shown {
            self.bot_places.shown = shown;
            self.bot_places.settled = false;
            self.bot_places.only_page = false;
            self.bot_places.asked_list = false;
            let asked = &mut self.bot_places.asked_chat;
            *asked = asked.filter(|&bot| shown == Some(BotPlace::Bot(bot)));
            let unread = &mut self.bot_places.unread_run;
            *unread = unread.filter(|&(_, bot)| shown == Some(BotPlace::Bot(bot)));
            self.sync_sidebar_bots();
        }
        let Some(place) = shown else {
            return Task::none();
        };
        if blocked {
            // Looked at again once that is decided.
            return Task::none();
        }
        let arrived = !self.bot_places.settled;
        let empty = self.workspace.shown().next().is_none();
        let left_page = empty && !arrived && self.bot_places.only_page;
        self.bot_places.only_page = !empty && self.page_is_here() && !self.shows_beside_page();
        let BotPlace::Bot(id) = place else {
            self.bot_places.settled = true;
            return match empty {
                true if arrived => self.open_utility_card(CardKind::Automations),
                true => self
                    .leave_workspace()
                    .unwrap_or_else(|| self.open_utility_card(CardKind::Automations)),
                false => Task::none(),
            };
        };
        if (empty || self.bot_places.only_page) && self.bot_is_gone(id) {
            return self.leave_gone_bot();
        }
        // After a restart the list says first whether there is such a bot.
        if arrived
            && self.page_place() != place
            && !self.automation_ui.list_known()
            && self.automation_ui.list_failure().is_none()
        {
            return if std::mem::replace(&mut self.bot_places.asked_list, true) {
                Task::none()
            } else {
                self.apply_automation_ui(Action::ReadList, None, None)
            };
        }
        self.bot_places.settled = true;
        if empty {
            if self.bot_chat_sought == Some(id) {
                return Task::none();
            }
            // Nor is the page to be had while it holds another's changes.
            let elsewhere =
                self.automation_ui.holds_unsaved() && self.page_place() != BotPlace::Bot(id);
            if (left_page || elsewhere && !arrived)
                && let Some(left) = self.leave_workspace()
            {
                return left;
            }
            return self.open_automation(id);
        }
        if let Some(yielded) = self.yield_page_to_chat(id, arrived) {
            return yielded;
        }
        if self.bot_places.only_page {
            self.bot_places.stands_in = Some(id);
        }
        let page_here = self.page_is_here();
        if arrived && page_here {
            // Another bot may have had it since, or none after a restart.
            if self.page_place() != place
                && !self.page_is_written_on()
                && self.automation_ui.can_open_run()
            {
                return self.select_bot(id);
            }
        } else if arrived
            && self.durable.bot_pages.contains(&id)
            && !self.page_is_written_on()
            && self.automation_ui.can_open_run()
        {
            return self.return_bots_page(id);
        }
        let beside = page_here && self.shows_beside_page();
        if self.durable.bot_pages.contains(&id) != beside {
            let pages = &mut Arc::make_mut(&mut self.durable).bot_pages;
            if beside {
                pages.insert(id);
            } else {
                pages.remove(&id);
            }
        }
        Task::none()
    }

    /// Reads bot `id` into the page, wherever its pane is.
    pub(super) fn select_bot(&mut self, id: Uuid) -> Task<Message> {
        self.automation_ui.leave_commands();
        // A read in flight, such as a restored pane's first, would drop the
        // selection. A save or an open editor still keeps it back.
        if self.automation_ui.can_open_run() {
            self.automation_ui.make_way();
        }
        self.automation_ui.read_list_later();
        self.update_automation_ui(Action::Select(id))
    }

    /// Brings the page back beside the chat it was left beside, without
    /// taking the keyboard from it.
    fn return_bots_page(&mut self, id: Uuid) -> Task<Message> {
        let focused = self.workspace.focused();
        let page = self.unasked(|app| {
            let page = app.open_utility_card(CardKind::Automations);
            let Some(focused) = focused else {
                return page;
            };
            let back = match app.workspace.focus(focused) {
                Ok(update) => app.apply_viewport(update, true, DurableChange::None),
                Err(_) => Task::none(),
            };
            Task::batch([page, back])
        });
        Task::batch([page, self.select_bot(id)])
    }

    /// Files the chat of each bot's newest run in the bot's place, beside what
    /// is open there and instead of those filed so before it. Where the
    /// window shows that place, it appears. The daemon does this itself for a
    /// bot with a channel. A chat that was closed here stays closed.
    fn file_newest_runs(&mut self) -> Task<Message> {
        use crate::agent_execution::{Agent, Origin};

        // Agents come and go with the model, and bots with their list.
        let model = (self.workspace_model.identity, self.workspace_model.sequence);
        if self.bot_places.filed == Some(model)
            || self.slots_shown()
            // Nothing can be saved now, so it is looked at again.
            || self.workspace_write_held()
        {
            return Task::none();
        }
        self.bot_places.filed = Some(model);
        self.forget_kept_bot_runs();
        let mut newest = HashMap::<Uuid, &Agent>::new();
        for agent in &self.workspace_model.agents {
            if let Origin::Automation { id } = agent.origin
                && self.agent_bot_strip(agent).is_some()
            {
                let newest = newest.entry(id).or_insert(agent);
                if agent.created_ms > newest.created_ms {
                    *newest = agent;
                }
            }
        }
        let runs: Vec<_> = newest
            .into_iter()
            .filter(|(id, agent)| {
                let card = CardId::from_uuid(agent.id.as_uuid());
                !agent.closed
                    && self.card_state(card).is_none()
                    && !self.shared_views.closed.contains(&card)
                    && self.bot_summary(*id).is_some_and(|row| {
                        row.visibility == crate::automations::Visibility::Headfull
                    })
            })
            .map(|(id, agent)| (id, agent.clone()))
            .collect();
        let mut shown = Vec::new();
        for (id, agent) in runs {
            // One whose session isn't known yet changes the model with it.
            if let Some(adopted) = self.adopt_execution_agent(&agent) {
                shown.push(adopted);
                self.replace_bot_runs(id, CardId::from_uuid(agent.id.as_uuid()));
            }
        }
        Task::batch(shown)
    }

    /// Forgets which chats bots' places showed by themselves where those are
    /// gone, or are the person's since they wrote in them.
    fn forget_kept_bot_runs(&mut self) {
        if self.durable.bot_runs.is_empty() {
            return;
        }
        let taken: HashSet<_> = self
            .workspace_model
            .agents
            .iter()
            .filter(|agent| {
                !matches!(
                    agent.origin,
                    crate::agent_execution::Origin::Automation { .. }
                )
            })
            .map(|agent| CardId::from_uuid(agent.id.as_uuid()))
            .collect();
        let stale: Vec<_> = self
            .durable
            .bot_runs
            .iter()
            .copied()
            .filter(|card| {
                taken.contains(card)
                    || !self
                        .card_state(*card)
                        .is_some_and(|card| card.existence.is_open())
            })
            .collect();
        if !stale.is_empty() {
            let runs = &mut Arc::make_mut(&mut self.durable).bot_runs;
            runs.retain(|card| !stale.contains(card));
        }
    }

    /// Has `card` be the chat that the place of bot `id` shows by itself: any
    /// it showed so before are put away, but for one the person is in.
    fn replace_bot_runs(&mut self, id: Uuid, card: CardId) {
        let strip = BotPlace::Bot(id).strip();
        let remembered = self
            .worktree_focus
            .get(&strip)
            .or_else(|| self.durable.worktree_focus.get(&strip))
            .copied();
        for earlier in self.unread_bot_runs(id) {
            if earlier != card && self.workspace.focused() != Some(earlier) {
                self.put_away_bot_chat(earlier);
            }
        }
        // The place comes back on the new one where it was left on one that
        // was put away.
        if let Some(focused) = remembered
            && self.card_state(focused).is_none()
        {
            self.worktree_focus.insert(strip.clone(), card);
            Arc::make_mut(&mut self.durable)
                .worktree_focus
                .insert(strip, card);
        }
        Arc::make_mut(&mut self.durable).bot_runs.insert(card);
    }

    /// The chats that the place of bot `id` shows by itself.
    fn unread_bot_runs(&self, id: Uuid) -> Vec<CardId> {
        self.durable
            .bot_runs
            .iter()
            .copied()
            .filter(|&card| self.card_bot_place(card) == Some(id))
            .collect()
    }

    /// Whether the place of bot `id` may show an earlier run's chat than its
    /// latest, which nobody asked for.
    pub(super) fn may_show_an_earlier_run(&self, id: Uuid) -> bool {
        self.unread_bot_runs(id)
            .into_iter()
            .any(|card| !self.shared_chat_has_local_work(card))
    }

    /// The latest chat of bot `id`, looked for because its place showed an
    /// earlier one, takes that one's place once it is open there.
    pub(super) fn show_latest_run(&mut self, id: Uuid, card: CardId) {
        if self
            .card_state(card)
            .is_some_and(|card| card.existence.is_open())
            && self.card_bot_place(card) == Some(id)
        {
            self.replace_bot_runs(id, card);
        }
    }

    /// The chat that the empty place of bot `id` was just filled with gives
    /// way to the next run's: only the bot was asked for, not this chat.
    pub(super) fn expect_next_run_in_its_place(&mut self, id: Uuid) {
        if self.shown_bot_place() == Some(BotPlace::Bot(id))
            && let Some(card) = self.workspace.focused()
            && self.shows_run_of(card, id)
        {
            Arc::make_mut(&mut self.durable).bot_runs.insert(card);
        }
    }

    /// The strip `agent` is shown in when it is a run of a bot without a
    /// project: no worktree the window lists holds that bot's folder.
    pub(super) fn agent_bot_strip(&self, agent: &crate::agent_execution::Agent) -> Option<PathBuf> {
        let crate::agent_execution::Origin::Automation { id } = agent.origin else {
            return None;
        };
        (crate::automations::folder_bot(&agent.spec.target.directory) == Some(id))
            .then(|| BotPlace::Bot(id).strip())
    }

    /// Goes to the pane of `agent`, a run of a bot without a project, in that
    /// bot's place. It is opened there if it isn't open, even if it was closed.
    pub(super) fn open_bot_strip_pane(
        &mut self,
        agent: &crate::agent_execution::Agent,
    ) -> Option<Task<Message>> {
        use crate::agent_execution::{HostedSession, Surface};

        let place = BotPlace::at(&self.agent_bot_strip(agent)?)?;
        if self.workspace.pending_close().is_some() {
            return None;
        }
        let card = CardId::from_uuid(agent.id.as_uuid());
        // It was asked for, so it stays.
        if self.durable.bot_runs.contains(&card) {
            Arc::make_mut(&mut self.durable).bot_runs.remove(&card);
        }
        let open = self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open())
            && !self.returned_close_is_hidden(card);
        let mut adopted = Task::none();
        if !open {
            match agent.spec.surface {
                Surface::Chat => agent.session.clone(),
                Surface::Terminal => agent.console.clone().map(HostedSession::Terminal),
            }
            .filter(HostedSession::has_complete_proof)?;
            if self.refuse_workspace_write() {
                return None;
            }
            if self.closed_pane(card).is_some() || self.shared_views.closed.contains(&card) {
                self.shared_views.closed.remove(&card);
                self.recently_closed.retain(|(closed, _)| closed.id != card);
                self.let_closed_card_return(card);
            }
        }
        let shown = self.show_bot_place(place);
        if !open {
            adopted = self.adopt_execution_agent(agent)?;
        }
        let focus = self.dispatch(Message::FocusCard(card));
        Some(Task::batch([shown, adopted, focus]))
    }

    /// The place a chat opened from the history of runs belongs in: its bot's,
    /// unless it worked in a folder that isn't its bot's to run in, such as
    /// somebody's worktree.
    pub(super) fn run_chat_place(&self, card: CardId, directory: &Path) -> Option<BotPlace> {
        if let Some(bot) = crate::automations::folder_bot(directory) {
            return Some(BotPlace::Bot(bot));
        }
        let bot = *self.bot_places.runs.get(&card)?;
        let row = self.bot_summary(bot)?;
        let chosen = row.channel.is_some() && !row.own_channel;
        (!chosen && row.directory == directory).then_some(BotPlace::Bot(bot))
    }

    /// Where new panes start in the place that the window shows, if it is a
    /// bot's: where the bot works.
    pub(super) fn bot_place_directory(&self) -> Option<PathBuf> {
        match self.shown_bot_place()? {
            BotPlace::Bot(id) => self
                .bot_summary(id)
                .map(|row| row.directory.clone())
                .filter(|directory| !directory.as_os_str().is_empty()),
            BotPlace::Shared => None,
        }
    }
}
