//! Back and forward through the places a window has been, as the mouse's
//! side buttons ask: its channels, worktrees, folders and bots, in the order
//! they were gone to. The workspace switcher orders the same places by when
//! each was last used, so a tap there goes between two of them; this goes on
//! to the one before.

use super::*;
use repository_widget::Travel;

/// How many places are kept each way.
const LIMIT: usize = 64;

/// What decides the place on screen, cheap enough to compare on each update.
type Shown = (Option<crate::model::ChannelId>, Option<PathBuf>);

#[derive(Debug, Default)]
pub(super) struct PlaceTrail {
    shown: Option<Shown>,
    /// `None` at a place nothing leads back to, such as the list of bots.
    here: Option<WorkspaceDestination>,
    /// The nearest last, in both.
    back: Vec<WorkspaceDestination>,
    forward: Vec<WorkspaceDestination>,
}

impl PlaceTrail {
    /// Somewhere new, which ends the way forward as in a browser.
    fn arrive(&mut self, place: Option<WorkspaceDestination>) {
        if place == self.here {
            return;
        }
        if let Some(left) = self.here {
            self.back.push(left);
            if self.back.len() > LIMIT {
                self.back.remove(0);
            }
            self.forward.clear();
        }
        self.here = place;
    }

    /// The places that way, nearest first.
    fn ahead(&self, travel: Travel) -> impl Iterator<Item = WorkspaceDestination> + '_ {
        match travel {
            Travel::Back => &self.back,
            Travel::Forward => &self.forward,
        }
        .iter()
        .rev()
        .copied()
    }

    /// Went to `place`, past the `passed` nearer ones, which are gone.
    fn step(&mut self, travel: Travel, passed: usize, place: WorkspaceDestination) {
        let (from, to) = match travel {
            Travel::Back => (&mut self.back, &mut self.forward),
            Travel::Forward => (&mut self.forward, &mut self.back),
        };
        from.truncate(from.len().saturating_sub(passed + 1));
        to.extend(self.here.replace(place));
    }
}

impl Cagents {
    fn shown_place_is(&self, shown: &Shown) -> bool {
        shown.0 == self.durable.active_channel
            && shown.1.as_deref() == self.active_workspace.as_deref()
    }

    /// Adds the place on screen to the trail, however it was gone to.
    pub(super) fn note_place(&mut self) {
        let moved = !self
            .place_trail
            .shown
            .as_ref()
            .is_some_and(|shown| self.shown_place_is(shown));
        // A place whose project is still loading has no name yet.
        if !moved && self.place_trail.here.is_some() {
            return;
        }
        let place = self.active_workspace_destination();
        if moved {
            self.place_trail.shown = Some((
                self.durable.active_channel,
                self.active_workspace.as_deref().map(Path::to_path_buf),
            ));
            self.place_trail.arrive(place);
        } else {
            self.place_trail.here = place;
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
        // The workspace's slots come from anywhere, and stay as they are. A
        // held switcher is a choice of place being made.
        if self.workspace_inputs_blocked()
            || self.slots_shown()
            || self.chrome_ui.workspace_preview.is_some()
        {
            return Task::none();
        }
        self.note_place();
        let rows = self.workspace_actions();
        let found = self
            .place_trail
            .ahead(travel)
            .enumerate()
            .find_map(|(passed, place)| {
                let (place, action) = self.place_action(&rows, place)?;
                (Some(place) != self.place_trail.here).then_some((passed, place, action))
            });
        let Some((passed, place, action)) = found else {
            return Task::none();
        };
        if self.focused_repository_is_saving() {
            self.report_command_awaits_save();
            return Task::none();
        }
        let task = self.dispatch(Message::Sidebar(action));
        if self.active_workspace_destination() == Some(place) {
            self.place_trail.step(travel, passed, place);
            self.place_trail.shown = Some((
                self.durable.active_channel,
                self.active_workspace.as_deref().map(Path::to_path_buf),
            ));
        }
        task
    }

    /// What goes to `place`, and where that is now, or `None` once it is
    /// gone or being deleted.
    fn place_action(
        &self,
        rows: &HashMap<WorkspaceDestination, SidebarAction>,
        place: WorkspaceDestination,
    ) -> Option<(WorkspaceDestination, SidebarAction)> {
        // The switcher leaves out a bot neither kept in the sidebar nor
        // known to have been visited, and one may have gained a channel.
        let channel = match place {
            WorkspaceDestination::Bot(id) => match self.bot_channel(id) {
                Some(channel) => channel,
                None => {
                    return self
                        .sidebar_model
                        .bots
                        .iter()
                        .any(|bot| bot.id == id)
                        .then_some((place, SidebarAction::OpenBot(id)));
                }
            },
            WorkspaceDestination::Channel(id) if self.channel_bot(id).is_some() => id,
            _ => return Some((place, rows.get(&place)?.clone())),
        };
        self.durable
            .channels
            .iter()
            .any(|row| row.id == channel)
            .then_some((
                WorkspaceDestination::Channel(channel),
                SidebarAction::OpenChannel {
                    channel_id: channel,
                },
            ))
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
            .map(|id| WorkspaceDestination::Bot(Uuid::from_u128(id)))
            .collect();
        let mut trail = PlaceTrail::default();
        for bot in &bots {
            trail.arrive(Some(*bot));
            trail.arrive(Some(*bot));
        }
        assert_eq!(trail.back.len(), LIMIT);
        assert_eq!(
            trail.ahead(Travel::Back).next(),
            bots.iter().rev().nth(1).copied()
        );
        // From a place with no name, back leads to the one before it.
        trail.arrive(None);
        assert_eq!(trail.ahead(Travel::Back).next(), bots.last().copied());
        trail.step(Travel::Back, 0, *bots.last().unwrap());
        assert_eq!(trail.here, bots.last().copied());
        assert_eq!(trail.ahead(Travel::Forward).next(), None);
    }
}
