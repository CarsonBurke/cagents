//! Back and forward through the places a window has been, as the mouse's
//! side buttons ask: its channels, worktrees, folders and bots, in the order
//! they were gone to. The workspace switcher orders the same places by when
//! each was last used, so a tap there goes between two of them; this goes on
//! to the one before.

use super::{bot_place::BotPlace, *};
use crate::model::ChannelId;
use crate::sidebar::{SelectionIntent, SelectionRow};
use repository_widget::Travel;
use uuid::Uuid;

/// How many places are kept each way.
const LIMIT: usize = 64;

/// Somewhere the window can be. A bot's own channel is that channel.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Place {
    Channel(ChannelId),
    Bot(Uuid),
    /// The strip of a worktree or folder, which a project's page is in too.
    Checkout(PathBuf),
}

#[derive(Debug, Default)]
pub(super) struct PlaceTrail {
    /// `None` at a place nothing leads back to, such as the list of bots.
    here: Option<Place>,
    /// The nearest last, in both.
    back: Vec<Place>,
    forward: Vec<Place>,
}

impl PlaceTrail {
    /// Somewhere new, which ends the way forward as in a browser.
    fn arrive(&mut self, place: Option<Place>) {
        if let Some(left) = std::mem::replace(&mut self.here, place) {
            self.back.push(left);
            if self.back.len() > LIMIT {
                self.back.remove(0);
            }
        }
        self.forward.clear();
    }

    /// The places that way, the nearest last.
    fn ahead(&self, travel: Travel) -> &[Place] {
        match travel {
            Travel::Back => &self.back,
            Travel::Forward => &self.forward,
        }
    }

    /// Takes the place at `at` that way, and the nearer ones passed over on
    /// the way there, off the trail.
    fn leave_out(&mut self, travel: Travel, at: usize) {
        match travel {
            Travel::Back => &mut self.back,
            Travel::Forward => &mut self.forward,
        }
        .truncate(at);
    }

    /// Went that way to `place`, which [`Self::leave_out`] took off.
    fn step(&mut self, travel: Travel, place: Option<Place>) {
        let left = std::mem::replace(&mut self.here, place);
        match travel {
            Travel::Back => &mut self.forward,
            Travel::Forward => &mut self.back,
        }
        .extend(left);
    }
}

impl Cagents {
    fn place_on_screen(&self) -> Option<Place> {
        if let Some(channel) = self.durable.active_channel {
            return Some(Place::Channel(channel));
        }
        let strip = self.active_workspace.as_deref()?;
        match BotPlace::at(strip) {
            Some(BotPlace::Bot(bot)) => Some(Place::Bot(bot)),
            Some(BotPlace::Shared) => None,
            None => Some(Place::Checkout(strip.to_path_buf())),
        }
    }

    /// Whether `place` is on screen, asked after every update.
    fn is_at(&self, place: Option<&Place>) -> bool {
        match (place, self.durable.active_channel) {
            (Some(Place::Channel(channel)), shown) => shown == Some(*channel),
            (_, Some(_)) => false,
            (Some(Place::Checkout(strip)), None) => {
                self.active_workspace.as_deref() == Some(strip.as_path())
            }
            (place, None) => self.place_on_screen().as_ref() == place,
        }
    }

    /// Adds the place on screen to the trail, however it was gone to.
    pub(super) fn note_place(&mut self) {
        // The workspace's slots come from anywhere, and are no place.
        if self.slots_shown() || self.is_at(self.place_trail.here.as_ref()) {
            return;
        }
        let place = self.place_on_screen();
        // A bot's first run can give it a channel while it is on screen.
        if let (Some(Place::Bot(bot)), Some(Place::Channel(channel))) =
            (&self.place_trail.here, &place)
            && self.channel_bot(*channel) == Some(*bot)
        {
            self.place_trail.here = place;
        } else {
            self.place_trail.arrive(place);
        }
    }

    /// The mouse's back or forward button. An editor in front goes through
    /// its own jumps first, then the window through its places.
    pub(super) fn travel_by_mouse(&mut self, travel: Travel) -> Task<Message> {
        if self.can_travel(travel) {
            return self.travel(travel);
        }
        self.travel_places(travel)
    }

    fn travel_places(&mut self, travel: Travel) -> Task<Message> {
        // The slots stay as they are. A held switcher is a choice of place
        // being made.
        if self.workspace_inputs_blocked()
            || self.slots_shown()
            || self.chrome_ui.workspace_preview.is_some()
        {
            return Task::none();
        }
        self.note_place();
        // Owners of panes, which say what a strip holds.
        self.refresh_worktree_owners(None);
        let found = self
            .place_trail
            .ahead(travel)
            .iter()
            .enumerate()
            .rev()
            .find_map(|(at, place)| {
                let place = self.place_still_there(place)?;
                (!self.is_at(Some(&place))).then_some((at, place))
            });
        let Some((at, place)) = found else {
            return Task::none();
        };
        if self.focused_repository_is_saving() {
            self.report_command_awaits_save();
            return Task::none();
        }
        // Going there is no arrival of its own.
        let mut trail = std::mem::take(&mut self.place_trail);
        trail.leave_out(travel, at);
        let task = self.go_to_place(place);
        // Somewhere that refuses them, and says so, isn't tried again.
        if !self.is_at(trail.here.as_ref()) {
            trail.step(travel, self.place_on_screen());
        }
        self.place_trail = trail;
        task
    }

    /// Where `place` is now, or `None` once it is gone or nothing is open in
    /// it. The buttons only go back to things: they never start one.
    fn place_still_there(&self, place: &Place) -> Option<Place> {
        let place = match place {
            Place::Bot(bot) => self
                .bot_channel(*bot)
                .map_or_else(|| place.clone(), Place::Channel),
            _ => place.clone(),
        };
        let there = match &place {
            Place::Channel(channel) => {
                !self.channel_ui.is_deleting(*channel) && self.channel_directory(*channel).is_some()
            }
            Place::Bot(bot) => self.sidebar_model.bots.iter().any(|row| row.id == *bot),
            Place::Checkout(strip) => {
                self.checkout_project(strip).is_some()
                    && self.deleting_worktree_reason(strip).is_none()
                    && (self.strip_holds_own_panes(strip)
                        || self.page_to_return_to(strip).is_some())
            }
        };
        there.then_some(place)
    }

    /// Whether the strip at `root` holds an open pane that isn't in every
    /// strip.
    fn strip_holds_own_panes(&self, root: &Path) -> bool {
        self.legacy_strip_holds_panes(root)
            || self.durable.cards.iter().any(|card| {
                card.existence.is_open()
                    && self
                        .worktree_owners
                        .get(&card.id)
                        .is_some_and(|owner| owner == root)
                    && !self
                        .durable
                        .channels
                        .iter()
                        .any(|channel| channel.cards.contains(&card.id))
            })
    }

    /// The project whose page was what the strip at `root` last showed.
    fn page_to_return_to(&self, root: &Path) -> Option<ProjectId> {
        let (project, _) = self.checkout_project(root)?;
        (self.leads_to_project_page(project.id)
            && worktree_ui::project_main_checkout(project) == root
            && !self.legacy_strip_holds_panes(root))
        .then_some(project.id)
    }

    fn go_to_place(&mut self, place: Place) -> Task<Message> {
        let shown = match place {
            Place::Channel(channel) => {
                self.capture_workspace_history();
                self.set_aside_sign_in(channel);
                let shown = self.navigate_to_channel(channel);
                self.select_sidebar_rows(SelectionRow::Channel(channel), SelectionIntent::Navigate);
                shown
            }
            Place::Bot(bot) if self.bot_place_holds_panes(bot) => {
                let loaded = self.ensure_bot_loaded(bot);
                Task::batch([self.show_bot_place(BotPlace::Bot(bot)), loaded])
            }
            // Only its page was there, which goes from bot to bot.
            Place::Bot(bot) => return self.open_automation(bot),
            Place::Checkout(strip) => {
                if let Some(project) = self.page_to_return_to(&strip) {
                    return self.open_project_page(project);
                }
                let row = self.checkout_project(&strip).map(|(project, worktree)| {
                    worktree.map_or(SelectionRow::Project(project.id), |worktree| {
                        SelectionRow::Worktree(project.id, worktree.id)
                    })
                });
                self.capture_workspace_history();
                let Some((_, shown)) = self.show_checkout_strip(&strip) else {
                    return Task::none();
                };
                if let Some(row) = row {
                    self.sidebar_state.select_checkout_row(row);
                    self.select_sidebar_rows(row, SelectionIntent::Navigate);
                }
                shown
            }
        };
        // With every tab there closed, it would come back empty.
        if self.workspace.shown().next().is_none()
            && let Some(card) = self.put_away_behind_row()
        {
            return Task::batch([shown, self.focus_attention_card(card)]);
        }
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::alt_tab_test_app;
    use super::*;

    fn press(app: &mut Cagents, travel: Travel) -> Option<WorkspaceDestination> {
        drop(app.update(Message::Travel(travel)));
        app.active_workspace_destination()
    }

    /// The test app, gone to its worktrees and its channel in the order the
    /// indices of its sidebar's rows say, and where each row leads.
    fn visited(order: &[usize]) -> (Cagents, Vec<Option<WorkspaceDestination>>) {
        let (mut app, _) = alt_tab_test_app();
        let rows = sidebar::workspace_cycle(&app.sidebar_model, &app.sidebar_state);
        for index in order {
            drop(app.update(Message::Sidebar(rows[*index].clone())));
        }
        (app, rows.iter().map(workspace_destination).collect())
    }

    #[test]
    fn the_side_buttons_retrace_the_places_a_window_went_to() {
        let (mut app, places) = visited(&[1, 2, 0]);
        let [channel, root, feature] = places[..] else {
            panic!("{places:?}");
        };
        assert_eq!(app.active_workspace_destination(), channel);
        // Further back each time, where the switcher would go to and fro.
        assert_eq!(press(&mut app, Travel::Back), feature);
        assert_eq!(press(&mut app, Travel::Back), root);
        assert_eq!(press(&mut app, Travel::Forward), feature);
        assert_eq!(press(&mut app, Travel::Forward), channel);
        assert_eq!(press(&mut app, Travel::Forward), channel);
        // Somewhere else ends the way forward, and is a step of its own.
        assert_eq!(press(&mut app, Travel::Back), feature);
        let rows = sidebar::workspace_cycle(&app.sidebar_model, &app.sidebar_state);
        drop(app.update(Message::Sidebar(rows[1].clone())));
        assert_eq!(press(&mut app, Travel::Forward), root);
        assert_eq!(press(&mut app, Travel::Back), feature);
    }

    #[test]
    fn a_place_that_is_gone_is_passed_over() {
        let (mut app, places) = visited(&[1, 2, 0]);
        let [channel, root, feature] = places[..] else {
            panic!("{places:?}");
        };
        let Some(WorkspaceDestination::Worktree(gone)) = feature else {
            panic!("{feature:?}");
        };
        app.sidebar_model.projects[0]
            .worktrees
            .retain(|worktree| worktree.id != gone);
        assert_eq!(press(&mut app, Travel::Back), root);
        assert_eq!(press(&mut app, Travel::Forward), channel);
    }

    #[test]
    fn a_held_switcher_keeps_the_side_buttons_out() {
        let (mut app, places) = visited(&[1, 2]);
        app.chrome_ui.workspace_preview =
            Some(sidebar::workspace_cycle(&app.sidebar_model, &app.sidebar_state)[0].clone());
        assert_eq!(press(&mut app, Travel::Back), places[2]);
    }

    #[test]
    fn the_trail_keeps_its_latest_places_and_skips_none_it_left() {
        let bots: Vec<_> = (0..LIMIT as u128 + 10)
            .map(|id| Place::Bot(Uuid::from_u128(id)))
            .collect();
        let mut trail = PlaceTrail::default();
        for bot in &bots {
            trail.arrive(Some(bot.clone()));
        }
        assert_eq!(trail.back.len(), LIMIT);
        assert_eq!(trail.back.last(), bots.iter().rev().nth(1));
        // From a place with no name, back leads to the one before it.
        trail.arrive(None);
        let last = trail.ahead(Travel::Back).last().cloned();
        trail.leave_out(Travel::Back, trail.back.len() - 1);
        assert_eq!(last.as_ref(), bots.last());
        trail.step(Travel::Back, last);
        assert_eq!(trail.here.as_ref(), bots.last());
        assert!(trail.forward.is_empty());
    }

    /// Opens the page of the repository of the test app, whose main checkout
    /// has nothing open but that, from its channel.
    fn on_a_page() -> (Cagents, ChannelId, ProjectId) {
        let (mut app, channel) = alt_tab_test_app();
        let main_pane = app.durable.cards[0].id;
        Arc::make_mut(&mut app.durable)
            .cards
            .retain(|card| card.id != main_pane);
        let project = app.sidebar_model.projects[0].id;
        go(
            &mut app,
            SidebarAction::OpenChannel {
                channel_id: channel,
            },
        );
        go(&mut app, SidebarAction::OpenProjectPage(project));
        assert_eq!(app.project_page.project(), Some(project));
        (app, channel, project)
    }

    fn go(app: &mut Cagents, action: SidebarAction) {
        drop(app.update(Message::Sidebar(action)));
    }

    #[test]
    fn a_projects_page_is_gone_back_to_and_starts_no_channel() {
        let (mut app, channel, project) = on_a_page();
        let page = app.active_workspace_destination();
        let channels = app.durable.channels.len();
        go(
            &mut app,
            SidebarAction::OpenChannel {
                channel_id: channel,
            },
        );
        assert_eq!(press(&mut app, Travel::Back), page);
        assert_eq!(app.project_page.project(), Some(project));
        assert!(app.workspace.shown().next().is_some());
        press(&mut app, Travel::Back);
        assert_eq!(app.durable.active_channel, Some(channel));
        assert_eq!(press(&mut app, Travel::Forward), page);
        assert_eq!(app.durable.channels.len(), channels);
    }

    #[test]
    fn a_closed_page_is_passed_over() {
        use crate::workspace_widget::GlobalShortcut::CloseFocusedCard;
        let (mut app, channel, _) = on_a_page();
        let feature = app.sidebar_model.projects[0].worktrees[1].path.clone();
        let channels = app.durable.channels.len();
        let page = app.utility_card(&CardKind::Settings).unwrap();
        drop(app.update(Message::RunCommand(CloseFocusedCard)));
        drop(app.update(Message::CommitClose(page)));
        assert_eq!(app.durable.active_channel, Some(channel));
        for travel in [Travel::Back, Travel::Back, Travel::Forward] {
            press(&mut app, travel);
            assert_eq!(app.durable.active_channel, Some(channel));
        }
        // Nor does it stand between two places that are still there.
        app.place_trail.back = vec![
            Place::Checkout(feature.clone()),
            Place::Checkout("/repo".into()),
        ];
        press(&mut app, Travel::Back);
        assert_eq!(app.active_workspace.as_ref(), Some(&feature));
        assert_eq!(app.durable.channels.len(), channels);
    }

    #[test]
    fn settings_that_took_the_page_leave_nothing_to_go_back_to() {
        let (mut app, channel, _) = on_a_page();
        let channels = app.durable.channels.len();
        go(
            &mut app,
            SidebarAction::OpenChannel {
                channel_id: channel,
            },
        );
        go(&mut app, SidebarAction::OpenSettings);
        press(&mut app, Travel::Back);
        assert_eq!(app.durable.active_channel, Some(channel));
        assert_eq!(app.durable.channels.len(), channels);
    }

    #[test]
    fn the_slots_leave_the_trail_as_it_was() {
        let (mut app, places) = visited(&[1, 2]);
        let back = app.place_trail.back.clone();
        app.slots_ui.installed = true;
        assert_eq!(press(&mut app, Travel::Back), places[2]);
        Arc::make_mut(&mut app.durable).active_channel = Some(app.durable.channels[0].id);
        app.note_place();
        assert_eq!(app.place_trail.back, back);
    }

    #[test]
    fn somewhere_new_ends_the_way_forward_from_a_place_with_no_name_too() {
        let bot = |id| Some(Place::Bot(Uuid::from_u128(id)));
        let mut trail = PlaceTrail::default();
        trail.arrive(bot(1));
        trail.arrive(bot(2));
        trail.leave_out(Travel::Back, 0);
        trail.step(Travel::Back, None);
        assert_eq!(trail.forward.len(), 1);
        trail.arrive(bot(3));
        assert!(trail.forward.is_empty());
    }

    #[test]
    fn going_back_to_an_empty_channel_starts_nothing_in_it() {
        for pane in [
            settings::DefaultPane::Terminal,
            settings::DefaultPane::NativeChat,
        ] {
            let (mut app, channel) = alt_tab_test_app();
            app.settings.default_channel_pane = pane;
            let feature = app.sidebar_model.projects[0].worktrees[1].path.clone();
            go(
                &mut app,
                SidebarAction::OpenChannel {
                    channel_id: channel,
                },
            );
            let durable = Arc::make_mut(&mut app.durable);
            let pane = durable.channels[0].cards.pop().unwrap();
            durable.channels[0].focused = None;
            durable.cards.retain(|card| card.id != pane);
            drop(app.show_checkout_strip(&feature));
            app.note_place();
            let cards: Vec<_> = app.durable.cards.iter().map(|card| card.id).collect();
            press(&mut app, Travel::Back);
            assert_eq!(app.durable.active_channel, Some(channel));
            let after: Vec<_> = app.durable.cards.iter().map(|card| card.id).collect();
            assert_eq!(after, cards);
        }
    }

    #[test]
    fn a_worktree_being_deleted_is_passed_over() {
        let (mut app, places) = visited(&[1, 2, 0]);
        let feature = app.sidebar_model.projects[0].worktrees[1].path.clone();
        app.project_ui.begin_deleting(feature);
        assert_eq!(press(&mut app, Travel::Back), places[1]);
    }
}
