//! The window's own view and the place it shows. The window's store has them
//! too, but only after a second or so, and in two separate saves.

use super::*;
use crate::model::ChannelId;
use crate::workspace::LeadingPane;

/// A [`Carry`].
pub(super) const VIEW: &str = "window.view";
/// A [`Strip`]. Apart from the view, as it moves with every frame of a scroll.
pub(super) const STRIP: &str = "window.strip";

#[derive(Serialize)]
struct Carry<'a> {
    view: Whole<'a>,
    place: Place,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Found {
    view: Option<serde_json::Value>,
    place: Place,
}

/// How far the strip that the window shows is scrolled.
#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Strip {
    offset: Option<f32>,
    /// The pane it rests on. See [`StripPlace`].
    pane: Option<LeadingPane>,
    /// It is the workspace's, and not the channel's or worktree's.
    slots: bool,
}

/// Which strip the window shows, and the panes focused in it.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Place {
    channel: Option<ChannelId>,
    worktree: Option<PathBuf>,
    /// The focused pane, in the workspace's strip or in the channel's or
    /// worktree's.
    focused: Option<CardId>,
    /// The pane the channel or worktree goes back to.
    returns_to: Option<CardId>,
}

impl Place {
    /// Has `workspace` open here.
    fn show(self, workspace: &mut WorkspaceState) {
        let Self {
            channel,
            worktree,
            focused,
            returns_to,
        } = self;
        // One made in the last moments may never have reached the store.
        if channel.is_some_and(|channel| !workspace.channels.iter().any(|kept| kept.id == channel))
        {
            return;
        }
        let is_open = |card: &CardId| {
            (workspace.cards.iter()).any(|kept| kept.id == *card && kept.existence.is_open())
        };
        let focused = focused.filter(is_open);
        let returns_to = returns_to.filter(is_open);
        match (channel, &worktree) {
            (Some(channel), _) => {
                for kept in &mut workspace.channels {
                    if kept.id == channel {
                        kept.focused = returns_to;
                    }
                }
            }
            (None, Some(worktree)) => match returns_to {
                Some(card) => {
                    workspace.worktree_focus.insert(worktree.clone(), card);
                }
                None => {
                    workspace.worktree_focus.remove(worktree);
                }
            },
            (None, None) => {}
        }
        workspace.active_channel = channel;
        workspace.active_worktree = worktree;
        workspace.focused = focused;
    }
}

impl State {
    /// The view the window had last, which has `workspace` open at the place
    /// it showed.
    pub(in crate::app) fn take_view(
        &mut self,
        workspace: &mut WorkspaceState,
    ) -> Option<WindowView> {
        let (found, missed): (Found, bool) = self.found.take(CarriedKey::Window, VIEW)?;
        if missed {
            return None;
        }
        let mut view = WindowView::read(found.view?)
            .inspect_err(|error| {
                // Its words would quote the view.
                let (line, column) = (error.line(), error.column());
                tracing::warn!(line, column, "could not read a carried window view");
            })
            .ok()?;
        if let Some((strip, false)) = self.found.take::<Strip>(CarriedKey::Window, STRIP)
            && let Some(offset) = strip.offset
        {
            let Place {
                channel, worktree, ..
            } = &found.place;
            let rests = StripPlace {
                offset,
                pane: strip.pane,
            };
            view.scroll_strip(strip.slots, *channel, worktree.as_deref(), rests);
        }
        found.place.show(workspace);
        Some(view)
    }
}

impl Cagents {
    pub(super) fn carry_view(&mut self) {
        self.carry_view_inner(None);
    }

    /// Hands over `view` (captured without its strip scroll) and the strip
    /// scroll before a save of the window's view marks itself with the
    /// resulting change count.
    pub(in crate::app) fn carry_view_snapshot(&mut self, view: &WindowView) {
        let Some(store) = self.carried.store.clone() else {
            return;
        };
        store.hold();
        self.carry_view_inner(Some(view));
        store.release();
    }

    fn carry_view_inner(&mut self, captured: Option<&WindowView>) {
        let rests = self.workspace.resting_place();
        let strip = Strip {
            offset: Some(rests.offset),
            pane: rests.pane,
            slots: self.slots_ui.installed,
        };
        if self.carried.strip.replace(strip) != Some(strip) {
            self.carried.set(CarriedKey::Window, STRIP, Some(&strip));
        }
        let stamp = self.window_view_stamp();
        let same = self.carried.view.replace(stamp) == Some(stamp);
        if same && cfg!(not(test)) {
            return;
        }
        let owned;
        let view = match captured {
            Some(view) => view,
            None => {
                owned = self.capture_view_but_strip();
                &owned
            }
        };
        let carry = Carry {
            view: Whole(view),
            place: self.shown_place(),
        };
        // Whatever a view gains has to move the stamp as well.
        #[cfg(test)]
        {
            let now = serde_json::to_value(&carry).unwrap();
            let before = self.carried.last_view.replace(now);
            if same {
                assert_eq!(self.carried.last_view, before);
                return;
            }
        }
        self.carried.set(CarriedKey::Window, VIEW, Some(&carry));
    }

    fn shown_place(&self) -> Place {
        Place {
            channel: self.durable.active_channel,
            worktree: self.active_workspace.clone(),
            focused: self.workspace.focused(),
            returns_to: self.returns_to(),
        }
    }

    /// The pane that the channel or worktree in view goes back to.
    pub(in crate::app) fn returns_to(&self) -> Option<CardId> {
        if !self.slots_ui.installed {
            return self.remembered_focus();
        }
        match (self.durable.active_channel, &self.active_workspace) {
            (Some(id), _) => (self.durable.channels.iter())
                .find(|channel| channel.id == id)
                .and_then(|channel| channel.focused),
            (None, Some(path)) => self.worktree_focus.get(path).copied(),
            (None, None) => None,
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::super::tests::alt_tab_test_app;
    use super::*;
    use crate::model::BootId;
    use crate::workspace_widget::WorkspaceViewportEvent;

    /// An update that changes nothing, which hands over what did before it.
    pub(in crate::app::carried_state) fn settle(app: &mut Cagents) {
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(1_600.0),
        }));
    }

    /// The window is killed, and another process reads what it had on disk.
    fn killed(app: &mut Cagents, store: &StateStore) -> State {
        settle(app);
        assert!(app.carried.flush());
        std::mem::forget(std::mem::take(&mut app.carried));
        State::open(store, app.durable.id)
    }

    pub(in crate::app::carried_state) fn store() -> (tempfile::TempDir, StateStore) {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("sessions.sqlite3");
        let store = StateStore::open(database, BootId::new("test")).unwrap();
        (directory, store)
    }

    #[test]
    fn a_killed_window_opens_on_what_it_showed_rather_than_what_it_last_saved() {
        let (_directory, store) = store();
        let (mut app, channel) = alt_tab_test_app();
        settle(&mut app);
        let saved = app.durable.as_ref().clone();
        let in_channel = saved.channels[0].cards[0];
        let in_feature = saved.cards[1].id;
        app.carried = State::open(&store, app.durable.id);

        drop(app.navigate_to_channel(channel));
        app.settings.sidebar_width = 301.0;
        app.settings_ui.search = "theme".into();
        let mut next = killed(&mut app, &store);
        let mut workspace = saved.clone();
        let view = next.take_view(&mut workspace).unwrap();
        assert_eq!(view.sidebar_width.to_bits(), 301.0_f32.to_bits());
        assert_eq!(view.settings_search, "theme");
        assert_eq!(workspace.active_channel, Some(channel));
        assert_eq!(workspace.focused, Some(in_channel));
        assert_eq!(
            view.channel_offsets.get(&channel),
            Some(&app.workspace.camera().offset())
        );
        assert_eq!(view.channel_places[&channel], app.workspace.resting_place());

        // The store has the channel by now, and the window goes on to a
        // worktree.
        let saved = workspace;
        app.carried = next;
        drop(app.select_worktree("/repo/feature".into(), false));
        let mut workspace = saved;
        killed(&mut app, &store).take_view(&mut workspace);
        assert_eq!(workspace.active_channel, None);
        assert_eq!(
            workspace.active_worktree.as_deref(),
            Some(Path::new("/repo/feature"))
        );
        assert_eq!(workspace.focused, Some(in_feature));
        assert_eq!(
            workspace.worktree_focus.get(Path::new("/repo/feature")),
            Some(&in_feature)
        );
    }

    #[test]
    fn a_window_killed_while_its_strip_slides_opens_where_it_was_heading() {
        let (_directory, store) = store();
        let (mut app, channel) = alt_tab_test_app();
        let durable = Arc::make_mut(&mut app.durable);
        let cards: Vec<_> = durable.cards.iter().map(|card| card.id).collect();
        durable.channels[0].cards.clone_from(&cards);
        durable.channels[0].focused = Some(cards[0]);
        settle(&mut app);
        drop(app.navigate_to_channel(channel));
        app.carried = State::open(&store, app.durable.id);

        drop(app.update(Message::FocusCard(cards[2])));
        let heading = app.workspace.camera().target();
        app.workspace.tick(std::time::Duration::from_millis(50));
        let camera = app.workspace.camera();
        assert!(camera.is_animating() && camera.offset() < heading);
        let mut workspace = app.durable.as_ref().clone();
        let view = killed(&mut app, &store).take_view(&mut workspace).unwrap();
        assert_eq!(view.channel_offsets[&channel], heading);
    }

    #[test]
    fn a_place_the_store_never_heard_of_leaves_the_one_it_has() {
        let (app, channel) = alt_tab_test_app();
        let mut workspace = app.durable.as_ref().clone();
        workspace.active_channel = Some(channel);
        let saved = workspace.clone();
        Place {
            channel: Some(ChannelId::new()),
            ..Place::default()
        }
        .show(&mut workspace);
        assert_eq!(workspace, saved);
    }

    #[test]
    fn a_view_that_another_version_had_open_since_is_left() {
        let (_directory, store) = store();
        let (mut app, channel) = alt_tab_test_app();
        settle(&mut app);
        let mut workspace = app.durable.as_ref().clone();
        let saved = workspace.clone();
        app.carried = State::open(&store, app.durable.id);
        drop(app.navigate_to_channel(channel));
        drop(killed(&mut app, &store));
        drop(Carried::open(&store, workspace.id, &[]).0.unwrap());
        let mut next = State::open(&store, workspace.id);
        assert!(next.take_view(&mut workspace).is_none());
        assert_eq!(workspace, saved);
    }

    #[test]
    fn a_view_keeps_what_only_another_version_knows_of_it() {
        let (mut app, _) = alt_tab_test_app();
        app.settings_ui.search = "before".into();
        let mut saved = serde_json::to_value(Whole(&app.capture_window_view())).unwrap();
        saved["later"] = serde_json::json!({"nested": [1, 2]});
        saved["sidebar"]["later"] = serde_json::json!("kept");
        let view = WindowView::read(saved).unwrap();
        drop(app.restore_window_view(Some(view), None));
        app.settings_ui.search = "after".into();
        let again = serde_json::to_value(Whole(&app.capture_window_view())).unwrap();
        assert_eq!(again["later"], serde_json::json!({"nested": [1, 2]}));
        assert_eq!(again["sidebar"]["later"], "kept");
        assert_eq!(again["settings_search"], "after");
    }

    /// What it knows under a name it had once is written under one name only:
    /// a view with both couldn't be read.
    #[test]
    fn a_view_with_a_former_name_in_it_reads_again_once_saved() {
        let (app, _) = alt_tab_test_app();
        let mut saved = serde_json::to_value(Whole(&app.capture_window_view())).unwrap();
        let sections = saved["context_sections"].as_object_mut().unwrap();
        sections.remove("work").unwrap();
        sections.insert("pull_requests".into(), false.into());
        let view = WindowView::read(saved).unwrap();
        let again = serde_json::to_value(Whole(&view)).unwrap();
        assert_eq!(again["context_sections"]["work"], false);
        assert!(WindowView::read(again).is_ok());
    }

    #[test]
    fn a_view_saved_by_an_older_version_alone_wins_over_what_was_carried() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("sessions.sqlite3");
        let (session, _) = SessionRuntime::open(&database, BootId::new("test")).unwrap();
        let store = session.operation_store();
        let (mut app, channel) = alt_tab_test_app();
        settle(&mut app);
        app.carried = State::open(&store, app.durable.id);
        app.carried.mark(&mut app.durable);
        let saved_workspace = app.durable.as_ref().clone();
        store
            .save_workspace(
                &saved_workspace,
                cagents_window_store::SnapshotBase {
                    workspace: 0,
                    cards: &BTreeMap::new(),
                },
            )
            .unwrap();
        app.session = Some(session);
        app.capture_window_view_save().unwrap().write().unwrap();
        let _session = app.session.take();

        // Change the view and move to a channel without saving either to
        // sessions.sqlite3.
        drop(app.navigate_to_channel(channel));
        app.settings.sidebar_width = 301.0;
        app.settings_ui.search = "carried".into();
        let mut carried_next = killed(&mut app, &store);
        let mut restored_workspace = saved_workspace.clone();
        let carried_view = carried_next.take_view(&mut restored_workspace).unwrap();
        assert_eq!(carried_view.sidebar_width.to_bits(), 301.0_f32.to_bits());
        assert_eq!(carried_view.settings_search, "carried");
        assert_eq!(restored_workspace.active_channel, Some(channel));
        drop(carried_next);

        // A version from before #10958 saves only window_view_v1, leaving the
        // workspace generation, its carried mark, and carried.sqlite3 alone.
        let mut older_view: serde_json::Value =
            serde_json::from_str(&store.load_window_view().unwrap().unwrap()).unwrap();
        older_view["sidebar_width"] = serde_json::json!(275.0);
        older_view["settings_search"] = serde_json::json!("older");
        store.save_window_view(&older_view.to_string()).unwrap();

        // Even if the next process dies before carrying anything new, the
        // stored view keeps winning and the carried place is left alone.
        for _ in 0..2 {
            let mut next = State::open(&store, saved_workspace.id);
            let mut workspace = saved_workspace.clone();
            assert!(next.take_view(&mut workspace).is_none());
            assert_eq!(workspace, saved_workspace);
        }

        let stored_view = WindowView::read(
            serde_json::from_str(&store.load_window_view().unwrap().unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(stored_view.sidebar_width.to_bits(), 275.0_f32.to_bits());
        assert_eq!(stored_view.settings_search, "older");

        // Later edits on top of the stored view carry normally again.
        app.carried = State::open(&store, saved_workspace.id);
        app.settings.sidebar_width = 333.0;
        app.settings_ui.search = "newest".into();
        let mut next = killed(&mut app, &store);
        let mut workspace = saved_workspace;
        let view = next.take_view(&mut workspace).unwrap();
        assert_eq!(view.sidebar_width.to_bits(), 333.0_f32.to_bits());
        assert_eq!(view.settings_search, "newest");
    }

    #[test]
    fn a_carried_view_written_without_newer_fields_still_reads() {
        let (_directory, store) = store();
        let (app, channel) = alt_tab_test_app();
        let mut workspace = app.durable.as_ref().clone();
        let in_channel = workspace.channels[0].cards[0];
        let carried =
            Carried::open_with_view_facets(&store, workspace.id, &[VIEW, STRIP], &[VIEW, STRIP])
                .0
                .unwrap();
        let view = serde_json::to_value(Whole(&app.capture_window_view())).unwrap();
        carried.keep(
            CarriedKey::Window,
            VIEW,
            &serde_json::json!({
                "view": view,
                "place": {
                    "channel": channel,
                    "focused": in_channel,
                },
            }),
        );
        drop(carried);

        let mut next = State::open(&store, workspace.id);
        let restored = next.take_view(&mut workspace).unwrap();
        assert_eq!(
            restored.sidebar_width.to_bits(),
            app.settings.sidebar_width.to_bits()
        );
        assert_eq!(workspace.active_channel, Some(channel));
        assert_eq!(workspace.focused, Some(in_channel));
    }
}
