use super::*;
use crate::model::{ProjectChannel, WorktreeId};

fn slots(cards: &[CardId]) -> Slots {
    Slots {
        cards: cards.to_vec(),
        active: true,
        widths: Vec::new(),
        entered_from: None,
    }
}

#[test]
fn opening_replaces_the_marked_slot_and_keeps_the_others() {
    let [a, b, c, d] = [CardId::new(), CardId::new(), CardId::new(), CardId::new()];
    let mut view = slots(&[a, b, c]);
    assert!(view.open(d, Some(b)));
    assert_eq!(view.cards(), [a, d, c]);
    // A pane already in a slot stays where it is.
    assert!(!view.open(a, Some(d)));
    assert_eq!(view.cards(), [a, d, c]);
    // With no slot marked, as in an empty workspace, it takes a new one.
    let e = CardId::new();
    assert!(view.open(e, None));
    assert_eq!(view.cards(), [a, d, c, e]);
}

#[test]
fn removing_a_slot_drops_only_that_reference() {
    let [a, b] = [CardId::new(), CardId::new()];
    let mut view = slots(&[a, b]);
    assert!(view.remove(a));
    assert!(!view.remove(a));
    assert_eq!(view.cards(), [b]);
}

#[test]
fn the_slots_follow_what_the_strip_did() {
    let [a, b, c, new] = [CardId::new(), CardId::new(), CardId::new(), CardId::new()];
    // A pane opened from `b` lands beside it, focused, and takes its slot;
    // `b` is still in the strip, which is then built again without it.
    let mut view = slots(&[a, b, c]);
    let followed = view.follow_strip(&[a, b, new, c], Some(new), None);
    assert_eq!(view.cards(), [a, new, c]);
    assert_eq!(
        followed,
        Followed {
            changed: true,
            rebuild: true
        }
    );
    // A pane that arrived passively, unfocused, has no slot.
    let mut view = slots(&[a, b]);
    let followed = view.follow_strip(&[a, b, new], Some(a), None);
    assert_eq!(view.cards(), [a, b]);
    assert!(followed.rebuild && !followed.changed);
    // A pane the strip is closing neither takes a slot nor leaves one.
    let mut view = slots(&[a, b]);
    assert_eq!(
        view.follow_strip(&[a, b, new], Some(new), Some(new)),
        Followed::default()
    );
    // A pane that replaced a slot's own, as a chat switched to its terminal,
    // keeps that slot rather than its neighbour's.
    let mut view = slots(&[a, b, c]);
    let followed = view.follow_strip(&[a, new, c], Some(new), None);
    assert_eq!(view.cards(), [a, new, c]);
    assert!(followed.changed && !followed.rebuild);
    // A closed pane leaves its slot, and a drag reorders the slots.
    let mut view = slots(&[a, b, c]);
    let followed = view.follow_strip(&[c, a], Some(a), None);
    assert_eq!(view.cards(), [c, a]);
    assert!(followed.changed && !followed.rebuild);
}

#[test]
fn a_window_saved_before_the_workspace_restores_with_none_and_an_empty_one_writes_nothing() {
    let saved: Slots = serde_json::from_str("{}").unwrap();
    assert!(saved.is_empty());
    assert_eq!(serde_json::to_string(&Slots::default()).unwrap(), "{}");
    let view = slots(&[CardId::new(), CardId::new()]);
    let round_trip: Slots = serde_json::from_str(&serde_json::to_string(&view).unwrap()).unwrap();
    assert_eq!(round_trip, view);
}

fn terminal(directory: &Path) -> CardState {
    let launch = LaunchRecipe {
        program: "/fixture-terminal-never-executed".into(),
        arguments: Vec::new(),
        working_directory: directory.into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    CardState {
        id: CardId::new(),
        generation: 0,
        title: "Fixture terminal".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::Terminal(TerminalSession {
            id: TerminalId::new(),
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
        }),
    }
}

/// A window on channel `first` (panes `a1`, `a2`, `a2` focused) of a
/// project that also has channel `second` (pane `b1`), with the experiment
/// as `enabled` says and its saved view restored.
struct Fixture {
    app: Cagents,
    first: ChannelId,
    second: ChannelId,
    a1: CardId,
    a2: CardId,
    b1: CardId,
    _directory: tempfile::TempDir,
}

fn fixture(enabled: bool) -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("alpha");
    std::fs::create_dir_all(&root).unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    let project = ProjectId::new();
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project,
        RepositoryId::new(),
        "alpha".into(),
        root.join(".git"),
        vec![SidebarWorktree::new(
            WorktreeId::new(),
            root.clone(),
            Some("main".into()),
            false,
            false,
            None,
            None,
            None,
        )],
        Vec::new(),
    )];
    app.settings
        .set_experiment(Experiment::WorkspaceView, enabled);
    let [a1, a2, b1] = [terminal(&root), terminal(&root), terminal(&root)];
    let (first, second) = (ChannelId::new(), ChannelId::new());
    let channel = |id, ordinal, title: &str, cards: Vec<CardId>| ProjectChannel {
        id,
        project_id: project,
        title: title.into(),
        title_source: Default::default(),
        ordinal,
        shared: false,
        focused: cards.last().copied(),
        cards,
        checkout: None,
    };
    let durable = Arc::make_mut(&mut app.durable);
    durable
        .channels
        .push(channel(first, 0, "First", vec![a1.id, a2.id]));
    durable
        .channels
        .push(channel(second, 1, "Second", vec![b1.id]));
    durable.active_channel = Some(first);
    durable.active_worktree = Some(root);
    durable.focused = Some(a2.id);
    let ids = (a1.id, a2.id, b1.id);
    durable.cards = vec![a1, a2, b1].into();
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1200.0);
    drop(app.restore_window_view(None, None));
    assert_eq!(app.durable.active_channel, Some(first));
    Fixture {
        app,
        first,
        second,
        a1: ids.0,
        a2: ids.1,
        b1: ids.2,
        _directory: directory,
    }
}

fn strip(app: &Cagents) -> Vec<CardId> {
    app.workspace.order().collect()
}

fn channel_cards(app: &Cagents, id: ChannelId) -> Vec<CardId> {
    app.durable
        .channels
        .iter()
        .find(|channel| channel.id == id)
        .unwrap()
        .cards
        .clone()
}

fn is_open(app: &Cagents, card: CardId) -> bool {
    app.card_state(card)
        .is_some_and(|state| state.existence.is_open())
}

#[test]
fn entering_shows_the_panes_on_screen_and_opening_a_channel_replaces_the_marked_slot() {
    let Fixture {
        mut app,
        first,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    app.card_state_mut(a1).unwrap().width_fraction = 0.8;
    drop(app.update(Message::Slots(Action::Toggle)));
    assert!(app.slots_shown());
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2]);
    assert_eq!(app.slots_target(), Some(a2));
    // The slots share the window as Fit panes to window shares it, and the
    // panes keep their own widths in their channel.
    let fitted = app
        .workspace
        .fitted_width(app.panes_side_by_side())
        .expect("a measured strip");
    for card in [a1, a2] {
        assert_eq!(app.workspace.card(card).unwrap().width, fitted);
    }
    assert_eq!(app.card_state(a1).unwrap().width_fraction, 0.8);

    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a1, b1], "b1 takes a2's slot");
    assert_eq!(strip(&app), [a1, b1]);
    assert_eq!(app.workspace.focused(), Some(b1));
    assert_eq!(app.durable.active_channel, Some(second));
    // Nothing moved between channels, and the replaced pane is still open.
    assert_eq!(channel_cards(&app, first), [a1, a2]);
    assert_eq!(channel_cards(&app, second), [b1]);
    assert!(is_open(&app, a2));

    // A pane from the Attention list takes the marked slot too, and one
    // already in a slot is only focused.
    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card: a2 })));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2]);
    assert_eq!(app.workspace.focused(), Some(a2));
    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card: a1 })));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2]);
    assert_eq!(app.workspace.focused(), Some(a1));
    assert_eq!(app.slots_target(), Some(a1));
}

/// A chat opened from a pane that isn't the marked one, as a control in it
/// can ask for, belongs with that pane.
#[test]
fn a_chat_opened_beside_a_pane_is_filed_in_that_panes_channel() {
    let Fixture {
        mut app,
        first,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    assert_eq!(app.placement_anchor(), Some(b1));
    let CardKind::Terminal(terminal) = app.card_state(a1).unwrap().kind.clone() else {
        panic!("a terminal pane");
    };
    let session = crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: terminal.launch,
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: crate::chat::NativeContinuity::ReconnectOnly,
    };
    drop(app.insert_chat_card(session, Some(a1), None));
    let opened = app.workspace.focused().unwrap();
    assert_eq!(channel_cards(&app, first), [a1, a2, opened]);
    assert_eq!(channel_cards(&app, second), [b1]);
}

#[test]
fn removing_a_slot_leaves_the_pane_open_in_its_channel() {
    let Fixture {
        mut app,
        first,
        a1,
        a2,
        ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    // The tab's close control takes the slot away in the workspace.
    assert!(matches!(
        app.close_control_message(a1),
        Message::Slots(Action::Remove(card)) if card == a1
    ));
    drop(app.update(app.close_control_message(a1)));
    assert_eq!(app.slots_ui.slots.cards(), [a2]);
    assert_eq!(strip(&app), [a2]);
    assert!(is_open(&app, a1), "the pane's session is not ended");
    assert_eq!(channel_cards(&app, first), [a1, a2]);

    // Leaving shows the channel with both of its panes.
    drop(app.update(Message::Slots(Action::Toggle)));
    assert!(!app.slots_shown());
    assert_eq!(strip(&app), [a1, a2]);
    assert!(matches!(app.close_control_message(a1), Message::CloseCard(card) if card == a1));
}

#[test]
fn open_in_its_channel_leaves_for_the_panes_channel() {
    let Fixture {
        mut app,
        first,
        second,
        a1,
        b1,
        ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    drop(app.update(Message::Slots(Action::OpenInChannel(a1))));
    assert!(!app.slots_shown());
    assert!(!app.slots_ui.slots.active());
    assert_eq!(app.durable.active_channel, Some(first));
    assert_eq!(app.workspace.focused(), Some(a1));
    // The slots are kept for the next visit.
    assert_eq!(app.slots_ui.slots.cards(), [a1, b1]);
}

#[test]
fn the_workspace_comes_back_with_the_window() {
    let Fixture {
        mut app,
        second,
        a1,
        b1,
        ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    let saved = serde_json::to_string(&app.capture_window_view()).unwrap();
    let view: WindowView = serde_json::from_str(&saved).unwrap();

    let mut restored = super::super::tests::context_inspector_test_app(false);
    restored.sidebar_model = app.sidebar_model.clone();
    restored.settings = app.settings.clone();
    restored.durable = Arc::clone(&app.durable);
    restored.workspace = Cagents::rebuild_workspace(&restored.durable);
    restored.workspace.resize_viewport(1200.0);
    drop(restored.restore_window_view(Some(view), None));
    assert!(restored.slots_shown());
    assert_eq!(restored.slots_ui.slots.cards(), [a1, b1]);
    assert_eq!(strip(&restored), [a1, b1]);
    assert_eq!(restored.durable.active_channel, Some(second));
}

#[test]
fn with_the_experiment_off_nothing_changes() {
    let Fixture {
        mut app, a1, a2, ..
    } = fixture(false);
    assert!(app.slots_control().is_none());
    assert!(
        app.withheld_shortcuts()
            .contains(workspace_widget::GlobalShortcut::ToggleWorkspace)
    );
    drop(app.update(Message::Slots(Action::Toggle)));
    assert!(!app.slots_shown());
    assert!(app.slots_ui.slots.is_empty());
    assert!(matches!(
        app.close_control_message(a1),
        Message::CloseCard(_)
    ));
    assert_eq!(strip(&app), [a1, a2]);

    // A window saved in the workspace, read with the experiment off, shows
    // its channel and keeps the slots for when it is turned back on.
    let Fixture {
        mut app, a1, a2, ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Slots(Action::Remove(a1))));
    app.settings
        .set_experiment(Experiment::WorkspaceView, false);
    drop(app.update(Message::Sidebar(SidebarAction::ToggleControls)));
    assert!(!app.slots_shown());
    assert_eq!(strip(&app), [a1, a2]);
    assert!(app.slots_ui.slots.active());
    assert_eq!(app.slots_ui.slots.cards(), [a2]);
}

#[test]
fn leaving_gives_the_return_channel_back_as_it_was() {
    let Fixture {
        mut app,
        first,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    let a3 = {
        let root = app.active_workspace.clone().unwrap();
        let card = terminal(&root);
        let id = card.id;
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(card);
        let channel = durable.channels.iter_mut().find(|c| c.id == first).unwrap();
        channel.cards.push(id);
        channel.focused = Some(a2);
        id
    };
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: first,
    })));
    assert_eq!(strip(&app), [a1, a2, a3]);
    drop(app.update(Message::Slots(Action::Toggle)));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2, a3]);
    // b1, from the second channel, takes a2's slot, and the window now
    // returns to the second channel.
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a1, b1, a3]);
    // A drag in the workspace orders its slots, not either channel.
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::Reordered {
            card: a3,
            before: Some(a1),
        },
    }));
    assert_eq!(app.slots_ui.slots.cards(), [a3, a1, b1]);
    drop(app.update(Message::Slots(Action::Toggle)));
    assert!(!app.slots_shown());
    assert_eq!(app.durable.active_channel, Some(second));
    assert_eq!(strip(&app), [b1], "the second channel gains no slot's pane");
    assert_eq!(channel_cards(&app, second), [b1]);
    assert_eq!(channel_cards(&app, first), [a1, a2, a3]);
    let focused = |id| {
        app.durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .unwrap()
            .focused
    };
    assert_eq!(
        focused(first),
        Some(a2),
        "the first channel keeps its focus"
    );
}

#[test]
fn going_to_a_pane_by_any_route_opens_it_in_the_marked_slot() {
    let Fixture {
        mut app,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Slots(Action::Remove(a1))));
    assert_eq!(strip(&app), [a2]);
    app.status = None;
    app.notices.clear();
    // As the palette's pane jump, a notification or an automation ask.
    drop(app.update(Message::FocusCard(b1)));
    assert_eq!(app.slots_ui.slots.cards(), [b1]);
    assert_eq!(app.workspace.focused(), Some(b1));
    assert_eq!(
        super::super::tests::last_notice(&app),
        None,
        "no notice that the pane is missing"
    );
    assert!(is_open(&app, a2));
}

#[test]
fn a_chat_returned_to_its_terminal_stays_in_its_channel_and_slot() {
    let Fixture {
        mut app,
        first,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a1, b1]);
    // The pane beside it comes from another channel, and closing it hands
    // focus there before the terminal replacing it opens.
    let CardKind::Terminal(session) = &app.card_state(b1).unwrap().kind else {
        unreachable!("the fixture's panes are terminals")
    };
    let launch = session.launch.clone();
    drop(
        app.remove_chat_card(b1, Some(launch))
            .expect("the return commits"),
    );
    app.reconcile_slots();
    let replacement = app.durable.focused.expect("the replacement is focused");
    assert_ne!(replacement, b1);
    assert!(is_open(&app, replacement));
    assert!(channel_cards(&app, second).contains(&replacement));
    assert_eq!(channel_cards(&app, first), [a1, a2]);
    assert_eq!(app.slots_ui.slots.cards(), [a1, replacement]);
}

#[test]
fn the_workspace_shortcut_works_only_with_the_experiment_on() {
    use workspace_widget::{GlobalShortcut, ShortcutSet};
    let withheld = |app: &Cagents| app.withheld_shortcuts().iter().collect::<Vec<_>>();
    let Fixture { mut app, .. } = fixture(true);
    // Put in slot N waits for slots to put things in. The checkouts
    // toggle's experiment is off.
    assert_eq!(
        app.withheld_shortcuts(),
        GlobalShortcut::ASSIGN_SLOTS
            .into_iter()
            .chain([GlobalShortcut::ToggleCheckouts])
            .collect::<ShortcutSet>()
    );
    drop(app.update(Message::RunCommand(GlobalShortcut::ToggleWorkspace)));
    assert!(app.slots_shown());
    assert_eq!(withheld(&app), [GlobalShortcut::ToggleCheckouts]);
    crate::app::tests::offer_sidebar_checkouts(&mut app);
    assert!(app.withheld_shortcuts().is_empty());
    drop(app.update(Message::RunCommand(GlobalShortcut::ToggleWorkspace)));
    assert!(!app.slots_shown());

    // Off, its chords reach the panes as if unbound, and do nothing.
    let Fixture { mut app, .. } = fixture(false);
    assert_eq!(
        app.withheld_shortcuts(),
        [GlobalShortcut::ToggleWorkspace]
            .into_iter()
            .chain(GlobalShortcut::ASSIGN_SLOTS)
            .chain([GlobalShortcut::ToggleCheckouts])
            .collect::<ShortcutSet>()
    );
    drop(app.update(Message::RunCommand(GlobalShortcut::ToggleWorkspace)));
    assert!(!app.slots_shown());
}

#[test]
fn the_workspace_chord_is_typing_until_the_experiment_is_on_and_follows_its_binding() {
    use super::super::tests::KeyPress;
    use workspace_widget::GlobalShortcut;
    let press = || {
        KeyPress::character("j")
            .code(keyboard::key::Code::KeyJ)
            .modifiers(keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT)
    };
    for enabled in [false, true] {
        let Fixture { mut app, .. } = fixture(enabled);
        app.settings.keyboard_shortcuts.toggle_workspace = vec!["Ctrl+Alt+J".into()];
        assert_eq!(
            app.offered_global_shortcut(&press().event()),
            enabled.then_some(GlobalShortcut::ToggleWorkspace)
        );
        assert_eq!(
            workspace_widget::is_offered_shortcut_press(
                &press().event(),
                &app.settings.keyboard_shortcuts,
                app.focused_pane(),
                app.withheld_shortcuts(),
            ),
            enabled,
            "the pane takes the chord as typing while the experiment is off"
        );
        drop(app.update(press().message(false)));
        assert_eq!(app.slots_shown(), enabled);
    }
}

#[test]
fn a_removed_slots_pane_goes_out_of_sight() {
    let Fixture { mut app, a1, .. } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    assert_eq!(app.exposure(a1), Exposure::Visible);
    drop(app.update(Message::Slots(Action::Remove(a1))));
    assert_eq!(app.exposure(a1), Exposure::Offscreen);
}

#[test]
fn a_resized_slot_keeps_its_width_in_the_workspace_alone() {
    let Fixture {
        mut app,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::ResizeCard {
        card: a1,
        width: 800.0,
    }));
    drop(app.update(Message::ResizeCardFinished(a1)));
    let resized = app
        .slots_ui
        .slots
        .width(a1)
        .expect("the slot keeps its width");
    assert_eq!(
        app.workspace.card(a1).unwrap().width,
        CardWidth::Fraction(resized)
    );
    // The pane keeps its own width in its channel.
    assert_eq!(app.card_state(a1).unwrap().width_fraction, 0.5);

    // Swapping another slot keeps it, and the pane arriving takes the
    // width of the slot it fills.
    drop(app.update(Message::FocusCard(a2)));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a1, b1]);
    assert_eq!(
        app.workspace.card(a1).unwrap().width,
        CardWidth::Fraction(resized)
    );

    // Fit panes to window shares the window again.
    drop(app.update(Message::FitPanes));
    assert_eq!(app.slots_ui.slots.width(a1), None);
    assert_eq!(app.card_state(a1).unwrap().width_fraction, 0.5);
}

#[test]
fn a_slot_leaving_lets_the_others_share_the_window_but_a_resized_one_keeps_its_width() {
    let Fixture {
        mut app,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    app.workspace.resize_viewport(2400.0);
    app.slots_ui.slots = slots(&[a1, a2, b1]);
    app.slots_ui.slots.set_active(false);
    drop(app.update(Message::Slots(Action::Toggle)));
    assert_eq!(strip(&app), [a1, a2, b1]);
    let most = app.panes_side_by_side();
    let thirds = app.workspace.fitted_width(most).unwrap();
    drop(app.update(Message::ResizeCard {
        card: a1,
        width: 700.0,
    }));
    drop(app.update(Message::ResizeCardFinished(a1)));
    let resized = CardWidth::Fraction(app.slots_ui.slots.width(a1).unwrap());
    assert_ne!(resized, thirds);

    // Removing a slot widens the rest that nobody sized.
    drop(app.update(Message::Slots(Action::Remove(b1))));
    assert_eq!(strip(&app), [a1, a2]);
    let halves = app.workspace.fitted_width(most).unwrap();
    assert_ne!(halves, thirds);
    assert_eq!(app.workspace.card(a1).unwrap().width, resized);
    assert_eq!(app.workspace.card(a2).unwrap().width, halves);

    // Closing a slot's pane lets the rest share the window as well.
    let Fixture {
        mut app,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    app.workspace.resize_viewport(2400.0);
    app.slots_ui.slots = slots(&[a1, a2, b1]);
    app.slots_ui.slots.set_active(false);
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::CloseCard(b1)));
    drop(app.update(Message::CommitClose(b1)));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2]);
    assert_eq!(strip(&app), [a1, a2]);
    for card in [a1, a2] {
        assert_eq!(app.workspace.card(card).unwrap().width, halves);
    }
}

#[test]
fn a_slot_names_where_its_pane_lives_and_goes_there_only_if_it_can() {
    let Fixture {
        mut app,
        a1,
        a2,
        _directory: directory,
        ..
    } = fixture(true);
    assert_eq!(app.slot_place(a1).as_deref(), Some("alpha \u{b7} First"));
    assert_eq!(app.slot_home_label(a1), Some("Open in its channel"));

    // A pane outside every channel goes by its worktree, and one in a
    // directory no project lists has nowhere to go.
    let worktree = terminal(&directory.path().join("alpha"));
    let elsewhere_path = directory.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere_path).unwrap();
    let elsewhere = terminal(&elsewhere_path);
    let (worktree_id, elsewhere_id) = (worktree.id, elsewhere.id);
    let durable = Arc::make_mut(&mut app.durable);
    let mut cards = durable.cards.iter().cloned().collect::<Vec<_>>();
    cards.extend([worktree, elsewhere]);
    durable.cards = cards.into();
    let (worktree, elsewhere) = (worktree_id, elsewhere_id);
    assert_eq!(
        app.slot_place(worktree).as_deref(),
        Some("alpha \u{b7} main")
    );
    assert_eq!(app.slot_home_label(worktree), Some("Open in its worktree"));
    assert_eq!(app.slot_place(elsewhere).as_deref(), Some("elsewhere"));
    assert_eq!(app.slot_home_label(elsewhere), None);

    app.slots_ui.slots = slots(&[a2, elsewhere]);
    app.slots_ui.slots.set_active(false);
    drop(app.update(Message::Slots(Action::Toggle)));
    assert_eq!(strip(&app), [a2, elsewhere]);
    drop(app.update(Message::Slots(Action::OpenInChannel(elsewhere))));
    assert!(app.slots_shown(), "the window stays in the workspace");
}

#[test]
fn leaving_goes_to_the_marked_slots_home_or_else_where_the_workspace_was_entered_from() {
    let Fixture {
        mut app,
        first,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    // The pane the person last worked in was in another channel.
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a1, b1]);
    drop(app.update(Message::FocusCard(a1)));
    assert_eq!(app.slots_target(), Some(a1));
    drop(app.update(Message::Slots(Action::Toggle)));
    assert!(!app.slots_shown());
    assert_eq!(app.durable.active_channel, Some(first));
    assert_eq!(app.workspace.focused(), Some(a1));

    // Marked in the second channel's pane, leaving goes there.
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::FocusCard(b1)));
    assert_eq!(app.slots_target(), Some(b1));
    drop(app.update(Message::Slots(Action::Toggle)));
    assert_eq!(app.durable.active_channel, Some(second));
    assert_eq!(app.workspace.focused(), Some(b1));

    // With every slot removed, leaving goes back where it was entered from,
    // not to the channel the last arrival came from.
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: first,
    })));
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    assert_eq!(app.durable.active_channel, Some(second));
    for card in app.slots_ui.slots.cards().to_vec() {
        drop(app.update(Message::Slots(Action::Remove(card))));
    }
    drop(app.update(Message::Slots(Action::Toggle)));
    assert!(!app.slots_shown());
    assert_eq!(app.durable.active_channel, Some(first));
    assert_eq!(strip(&app), [a1, a2]);

    // A channel deleted since gives way to the checkout it showed.
    drop(app.update(Message::Slots(Action::Toggle)));
    for card in app.slots_ui.slots.cards().to_vec() {
        drop(app.update(Message::Slots(Action::Remove(card))));
    }
    Arc::make_mut(&mut app.durable)
        .channels
        .retain(|channel| channel.id != first);
    let entered = app.active_workspace.clone();
    drop(app.update(Message::Slots(Action::Toggle)));
    assert!(!app.slots_shown());
    assert_eq!(app.durable.active_channel, None);
    assert_eq!(app.active_workspace, entered);
}

#[test]
fn leaving_from_a_pane_with_no_home_goes_back_where_the_workspace_was_entered_from() {
    let Fixture {
        mut app,
        first,
        second,
        a2,
        b1,
        _directory: directory,
        ..
    } = fixture(true);
    let elsewhere_path = directory.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere_path).unwrap();
    let elsewhere = terminal(&elsewhere_path);
    let elsewhere_id = elsewhere.id;
    let durable = Arc::make_mut(&mut app.durable);
    let mut cards = durable.cards.iter().cloned().collect::<Vec<_>>();
    cards.push(elsewhere);
    durable.cards = cards.into();
    app.slots_ui.slots = slots(&[b1, elsewhere_id]);
    app.slots_ui.slots.set_active(false);
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::FocusCard(elsewhere_id)));
    assert_eq!(app.slots_target(), Some(elsewhere_id));
    assert_eq!(app.slot_home_label(elsewhere_id), None);
    drop(app.update(Message::Slots(Action::Toggle)));
    assert!(!app.slots_shown());
    assert_eq!(app.durable.active_channel, Some(first));
    assert_ne!(app.durable.active_channel, Some(second));
    assert_eq!(app.workspace.focused(), Some(a2));
}

#[test]
fn turning_the_experiment_off_in_the_workspace_leaves_it_by_the_same_rule() {
    let Fixture {
        mut app,
        first,
        second,
        a1,
        ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    assert_eq!(app.durable.active_channel, Some(second));
    // Last worked in the first channel's pane, though the second channel
    // was opened last.
    drop(app.update(Message::FocusCard(a1)));
    assert_eq!(app.slots_target(), Some(a1));
    app.settings
        .set_experiment(Experiment::WorkspaceView, false);
    drop(app.update(Message::Sidebar(SidebarAction::ToggleControls)));
    assert!(!app.slots_shown());
    assert_eq!(app.durable.active_channel, Some(first));
    assert_eq!(app.workspace.focused(), Some(a1));

    // Turned back on, the workspace is entered from where the window is now.
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    app.settings.set_experiment(Experiment::WorkspaceView, true);
    drop(app.update(Message::Sidebar(SidebarAction::ToggleControls)));
    assert!(app.slots_shown());
    assert_eq!(
        app.slots_ui
            .slots
            .entered_from
            .as_ref()
            .and_then(|from| from.channel),
        Some(second)
    );
}

#[test]
fn where_the_workspace_was_entered_from_is_saved_with_the_window() {
    let Fixture { mut app, first, .. } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    let saved = serde_json::to_string(&app.slots_ui.slots).unwrap();
    let restored: Slots = serde_json::from_str(&saved).unwrap();
    assert_eq!(restored, app.slots_ui.slots);
    assert_eq!(
        restored.entered_from.and_then(|from| from.channel),
        Some(first)
    );
}

#[test]
fn turning_the_experiment_on_shows_its_shortcut_bound_again_and_saves_where_it_was_entered_from() {
    use workspace_widget::GlobalShortcut;
    let Fixture {
        mut app,
        first,
        _directory: directory,
        ..
    } = fixture(false);
    // Its chord was given to another action while the experiment was off,
    // and then taken back.
    app.settings.keyboard_shortcuts.toggle_workspace.clear();
    app.settings_ui.draft = SettingsDraft::from_settings(&app.settings);
    assert_eq!(
        app.settings_ui
            .draft
            .shortcut_value(GlobalShortcut::ToggleWorkspace),
        Some("")
    );
    drop(app.apply_setting_input(
        SettingsField::Experiment(Experiment::WorkspaceView),
        "true".into(),
    ));
    let default = KeyboardShortcuts::default().toggle_workspace;
    assert_eq!(app.settings.keyboard_shortcuts.toggle_workspace, default);
    assert_eq!(
        app.settings_ui
            .draft
            .shortcut_value(GlobalShortcut::ToggleWorkspace),
        Some(cagents::settings::format_chords(&default).as_str())
    );

    // A window left in the workspace when the experiment went off saves
    // where it is entered from as soon as it comes back.
    let (session, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("workspace-experiment-on"),
    )
    .unwrap();
    app.session = Some(session);
    app.slots_ui.slots.set_active(true);
    app.settings_persistence.window_view_save_pending = false;
    drop(app.update(Message::Sidebar(SidebarAction::ToggleControls)));
    assert!(app.slots_shown());
    assert_eq!(
        app.slots_ui
            .slots
            .entered_from
            .as_ref()
            .and_then(|from| from.channel),
        Some(first)
    );
    assert!(app.settings_persistence.window_view_save_pending);

    // Turned off again, it saves that the entry point is forgotten.
    app.settings_persistence.window_view_save_pending = false;
    app.settings
        .set_experiment(Experiment::WorkspaceView, false);
    drop(app.update(Message::Sidebar(SidebarAction::ToggleControls)));
    assert!(!app.slots_shown());
    assert!(app.slots_ui.slots.entered_from.is_none());
    assert!(app.settings_persistence.window_view_save_pending);
}

#[test]
fn a_shortcut_row_shows_a_chord_its_experiment_gave_up_when_a_refused_draft_lands() {
    use workspace_widget::GlobalShortcut;
    let Fixture { mut app, .. } = fixture(false);
    app.settings_ui.draft = SettingsDraft::from_settings(&app.settings);
    let defaults = KeyboardShortcuts::default();
    let workspace = defaults.toggle_workspace[0].clone();
    // Refused while another action holds its first chord.
    drop(app.apply_setting_input(
        SettingsField::ShortcutNewChannel,
        format!("{}, {workspace}", defaults.new_terminal[0]),
    ));
    assert!(
        app.settings_ui
            .invalid
            .contains_key(&SettingsField::ShortcutNewChannel)
    );
    // Freeing that chord lands it, and the hidden workspace shortcut gives
    // its chord up; its row says so.
    drop(app.apply_setting_input(SettingsField::ShortcutNewTerminal, "Ctrl+Alt+K".into()));
    assert!(
        !app.settings_ui
            .invalid
            .contains_key(&SettingsField::ShortcutNewChannel)
    );
    assert!(app.settings.keyboard_shortcuts.toggle_workspace.is_empty());
    assert_eq!(
        app.settings_ui
            .draft
            .shortcut_value(GlobalShortcut::ToggleWorkspace),
        Some("")
    );
}

#[test]
fn placing_a_pane_in_a_new_or_numbered_slot() {
    let [a, b, c, d] = [CardId::new(), CardId::new(), CardId::new(), CardId::new()];
    let mut view = slots(&[a, b, c]);
    view.set_width(b, 0.4);
    // The marked slot, as opening anything does.
    assert!(view.place(d, Placement::Marked, Some(b)));
    assert_eq!(view.cards(), [a, d, c]);
    assert_eq!(view.width(d), Some(0.4), "the slot keeps its width");
    // A new last slot, leaving the marked one alone.
    assert!(view.place(b, Placement::New, Some(d)));
    assert_eq!(view.cards(), [a, d, c, b]);
    assert!(!view.place(b, Placement::New, Some(d)), "already in a slot");
    // A numbered slot: a pane from elsewhere replaces its pane...
    let e = CardId::new();
    assert!(view.place(e, Placement::Slot(0), Some(d)));
    assert_eq!(view.cards(), [e, d, c, b]);
    // ...and one in another slot trades places with it, each slot keeping
    // its width.
    assert!(view.place(b, Placement::Slot(1), None));
    assert_eq!(view.cards(), [e, b, c, d]);
    assert_eq!(view.width(b), Some(0.4), "slot 2 keeps its width");
    assert_eq!(view.width(d), None);
    assert!(!view.place(b, Placement::Slot(1), None), "already there");
    // Past the last slot, the pane takes a new last slot.
    assert!(view.place(e, Placement::Slot(8), None));
    assert_eq!(view.cards(), [b, c, d, e]);
    assert!(!view.place(e, Placement::Slot(8), None), "already last");
    let f = CardId::new();
    assert!(view.place(f, Placement::Slot(8), None));
    assert_eq!(view.cards(), [b, c, d, e, f]);
}

#[test]
fn a_channel_or_pane_opens_in_a_new_slot_beside_the_marked_one() {
    use crate::sidebar::SelectionRow;
    // Outside the workspace there is no slot to open, and nothing happens.
    let Fixture {
        mut app,
        first,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    assert!(
        !app.sidebar_state
            .opens_in_new_slot(SelectionRow::Channel(second))
    );
    drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
        SelectionRow::Channel(second),
    ))));
    assert_eq!(app.durable.active_channel, Some(first));
    assert_eq!(strip(&app), [a1, a2]);

    drop(app.update(Message::Slots(Action::Toggle)));
    assert!(
        app.sidebar_state
            .opens_in_new_slot(SelectionRow::Channel(second))
    );
    drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
        SelectionRow::Channel(second),
    ))));
    assert_eq!(
        app.slots_ui.slots.cards(),
        [a1, a2, b1],
        "a2 keeps its slot"
    );
    assert_eq!(strip(&app), [a1, a2, b1]);
    assert_eq!(app.workspace.focused(), Some(b1));
    assert_eq!(channel_cards(&app, second), [b1]);
    // The placement was for that one opening: the next replaces the
    // marked slot as usual.
    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card: a2 })));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2, b1]);
    drop(app.update(Message::Slots(Action::Remove(b1))));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    assert_eq!(
        app.slots_ui.slots.cards(),
        [a1, b1],
        "b1 takes the marked slot"
    );

    // A pane row does the same.
    let Fixture {
        mut app,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
        SelectionRow::Card(b1),
    ))));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2, b1]);
    assert_eq!(app.workspace.focused(), Some(b1));
}

#[test]
fn put_in_slot_n_takes_the_focused_row_or_else_the_focused_pane() {
    use crate::sidebar::SelectionRow;
    let Fixture {
        mut app,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    // Nothing to put anywhere before the workspace shows.
    drop(app.update(Message::Slots(Action::Assign { slot: 0, row: None })));
    assert_eq!(strip(&app), [a1, a2]);
    drop(app.update(Message::Slots(Action::Toggle)));
    assert_eq!(app.workspace.focused(), Some(a2));

    // The focused pane trades places with slot 1's.
    drop(app.update(Message::Slots(Action::Assign { slot: 0, row: None })));
    assert_eq!(app.slots_ui.slots.cards(), [a2, a1]);
    assert_eq!(strip(&app), [a2, a1]);
    assert_eq!(app.workspace.focused(), Some(a2));
    // Past the last slot, it takes a new last one.
    drop(app.update(Message::Slots(Action::Assign { slot: 8, row: None })));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2]);

    // A focused channel row puts its pane in that slot, replacing its pane.
    drop(app.update(Message::Slots(Action::Assign {
        slot: 0,
        row: Some(SelectionRow::Channel(second)),
    })));
    assert_eq!(app.slots_ui.slots.cards(), [b1, a2]);
    assert_eq!(strip(&app), [b1, a2]);
    assert_eq!(app.workspace.focused(), Some(b1));
    // A focused pane row already in a slot moves there.
    drop(app.update(Message::Slots(Action::Assign {
        slot: 0,
        row: Some(SelectionRow::Card(a2)),
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a2, b1]);
    assert_eq!(strip(&app), [a2, b1]);
    // A checkout row is not a pane, and stays out of the slots.
    let project = app.sidebar_model.projects[0].id;
    drop(app.update(Message::Slots(Action::Assign {
        slot: 1,
        row: Some(SelectionRow::Project(project)),
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a2, b1]);
}

fn ctrl_enter() -> keyboard::Event {
    keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Enter),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::COMMAND,
        text: None,
        repeat: false,
    }
}

#[test]
fn ctrl_enter_on_a_palette_channel_opens_it_in_a_new_slot_only_in_the_workspace() {
    use super::super::palette_ui::{Action as Palette, workspace_key};
    let Fixture {
        mut app,
        first,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    // Outside the workspace the chord is not the palette's, and nothing opens.
    drop(app.update(Message::Palette(Palette::Query("#Second".into()))));
    drop(app.palette_key_event(&ctrl_enter()));
    assert_eq!(app.durable.active_channel, Some(first));
    assert_eq!(strip(&app), [a1, a2]);
    drop(app.update(Message::Palette(Palette::Close)));

    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Palette(Palette::Query("#Second".into()))));
    let (task, _) = app
        .palette_key_event(&ctrl_enter())
        .expect("the palette answers Ctrl+Enter on a channel");
    drop(task);
    assert_eq!(
        app.slots_ui.slots.cards(),
        [a1, a2, b1],
        "a2 keeps its slot"
    );
    assert_eq!(app.workspace.focused(), Some(b1));
    assert!(app.palette_surface().is_none(), "the palette closes");
    assert_eq!(
        app.settings.palette_recents.first().cloned(),
        workspace_key(SelectionRow::Channel(second)),
        "the channel ranks first among the recent results"
    );

    // A pane result goes to its new slot too, though going to a pane
    // waits for the palette to close.
    drop(app.update(Message::Slots(Action::Remove(b1))));
    drop(app.update(Message::Palette(Palette::Open)));
    drop(
        app.update(Message::Sidebar(SidebarAction::OpenPaletteResultInNewSlot(
            SelectionRow::Card(b1),
        ))),
    );
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2, b1]);
    assert_eq!(app.workspace.focused(), Some(b1));
    assert!(app.palette_surface().is_none(), "the palette closes");
    assert_eq!(
        app.settings.palette_recents.first(),
        Some(&format!("pane:{b1}"))
    );
}

#[test]
fn put_in_slot_entries_are_offered_in_the_palette_only_while_the_workspace_shows() {
    let offered = |app: &Cagents| {
        app.palette_entries()
            .iter()
            .filter(|(label, _, _)| label.starts_with("Put in workspace slot"))
            .count()
    };
    let Fixture { mut app, .. } = fixture(true);
    assert_eq!(offered(&app), 0);
    drop(app.update(Message::Slots(Action::Toggle)));
    assert_eq!(offered(&app), 9);
    let Fixture { app, .. } = fixture(false);
    assert_eq!(offered(&app), 0);
}

#[test]
fn a_slot_past_the_most_panes_side_by_side_is_refused_with_a_notice() {
    use super::super::palette_ui::{Action as Palette, NewSlotHint};
    use crate::sidebar::SelectionRow;
    let Fixture {
        mut app,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    app.settings.panes_side_by_side = 2;
    drop(app.update(Message::Slots(Action::Toggle)));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2]);
    app.notices.clear();
    for placement in [
        Message::Sidebar(SidebarAction::OpenInNewSlot(SelectionRow::Channel(second))),
        Message::Slots(Action::Assign {
            slot: 2,
            row: Some(SelectionRow::Channel(second)),
        }),
    ] {
        drop(app.update(placement));
        assert_eq!(app.slots_ui.slots.cards(), [a1, a2], "no slot is added");
        let entry = app.notices.recent().next().expect("the refusal says why");
        assert!(
            entry.notice.message.contains("2 slots"),
            "{}",
            entry.notice.message
        );
        assert_eq!(entry.expires_at, None, "a refusal waits to be read");
        app.notices.clear();
    }
    // Ctrl+Enter in the palette is refused the same way. The palette stays
    // open over the reason, and the refused result is not remembered as run.
    let recents = app.settings.palette_recents.clone();
    drop(app.update(Message::Palette(Palette::Query("#Second".into()))));
    drop(app.palette_key_event(&ctrl_enter()));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2]);
    assert!(app.palette_surface().is_some(), "the palette stays open");
    let reason = app.palette_refusal().expect("the palette says why");
    assert!(reason.contains("2 slots"), "{reason}");
    assert_eq!(app.notices.len(), 0, "no banner under the palette");
    assert_eq!(
        app.selected_new_slot_hint(),
        Some(NewSlotHint::Full),
        "the row says the slots are full"
    );
    // The reason belongs to its result: highlighting another hides it, and
    // so does opening the palette afresh.
    drop(app.update(Message::Palette(Palette::Query("#First".into()))));
    assert!(app.palette_refusal().is_none());
    drop(app.update(Message::Palette(Palette::Query("#Second".into()))));
    assert!(app.palette_refusal().is_some(), "back on its result");
    drop(app.update(Message::Palette(Palette::Close)));
    drop(app.update(Message::Palette(Palette::Query("#Second".into()))));
    assert!(app.palette_refusal().is_none());
    // Below the limit the row offers the chord.
    app.settings.panes_side_by_side = 3;
    assert_eq!(app.selected_new_slot_hint(), Some(NewSlotHint::Chord));
    app.settings.panes_side_by_side = 2;
    assert_eq!(app.settings.palette_recents, recents);
    drop(app.update(Message::Palette(Palette::Close)));
    // A channel with no pane open brings none, so it is not refused.
    Arc::make_mut(&mut app.durable)
        .channels
        .iter_mut()
        .find(|channel| channel.id == second)
        .expect("the fixture's second channel")
        .cards
        .clear();
    assert!(!app.refuse_slot_past_most(SelectionRow::Channel(second), Placement::New));
    assert!(app.status.is_none());
    Arc::make_mut(&mut app.durable)
        .channels
        .iter_mut()
        .find(|channel| channel.id == second)
        .expect("the fixture's second channel")
        .cards
        .push(b1);
    // A pane a slot holds only moves, and a numbered slot is replaced.
    app.settings.panes_side_by_side = 3;
    drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
        SelectionRow::Channel(second),
    ))));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2, b1]);
    app.settings.panes_side_by_side = 2;
    drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
        SelectionRow::Channel(second),
    ))));
    assert_eq!(
        app.slots_ui.slots.cards(),
        [a1, a2, b1],
        "a channel whose pane a slot holds adds none"
    );
    assert_eq!(app.notices.len(), 0);
    drop(app.update(Message::Slots(Action::Remove(b1))));
    drop(app.update(Message::Slots(Action::Assign {
        slot: 8,
        row: Some(SelectionRow::Card(a1)),
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a2, a1]);
    drop(app.update(Message::Slots(Action::Assign {
        slot: 0,
        row: Some(SelectionRow::Channel(second)),
    })));
    assert_eq!(app.slots_ui.slots.cards(), [b1, a1]);
    assert_eq!(app.notices.len(), 0);
}

/// The panes the open slot picker lists, in its order.
fn picked(app: &Cagents) -> Vec<CardId> {
    app.palette_entries()
        .into_iter()
        .map(|(_, _, message)| match message {
            Message::Slots(Action::Choose { card, .. }) => card,
            other => panic!("the slot picker lists only panes: {other:?}"),
        })
        .collect()
}

fn choose(app: &mut Cagents, pick: Pick, card: CardId) {
    use super::super::palette_ui::{Action as Palette, MessageBox};
    drop(
        app.update(Message::Palette(Palette::Run(MessageBox(Box::new(
            Message::Slots(Action::Choose { pick, card }),
        ))))),
    );
}

#[test]
fn swap_lists_the_panes_no_slot_shows_by_need_then_recency_and_fills_its_slot() {
    use crate::agent::{Activity, ActivityState, Provider};
    let Fixture {
        mut app,
        first,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    let root = app.durable.active_worktree.clone().unwrap();
    let [c, d, e] = [terminal(&root), terminal(&root), terminal(&root)];
    let [c, d, e] = [c, d, e].map(|card| {
        let id = card.id;
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(card);
        durable
            .channels
            .iter_mut()
            .find(|channel| channel.id == second)
            .unwrap()
            .cards
            .push(id);
        id
    });
    // Outside the workspace there is no slot to choose a pane for.
    drop(app.update(Message::Slots(Action::Pick(Pick::Add))));
    assert!(app.palette_surface().is_none());
    assert!(app.slots_add_control().is_none());

    drop(app.update(Message::Slots(Action::Toggle)));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2]);
    assert!(app.slots_add_control().is_some());
    // `c` waits on an answer, `e` works, and of the rest `b1` was used
    // last, then `d`.
    app.sidebar_state
        .set_card_activity(c, Activity::new(Provider::Claude, ActivityState::Question));
    app.sidebar_state
        .set_card_activity(e, Activity::new(Provider::Claude, ActivityState::Working));
    app.slots_ui.recent_panes = vec![a2, b1, d];
    drop(app.update(Message::Slots(Action::Pick(Pick::Replace(a1)))));
    assert!(app.palette_surface().is_some());
    assert_eq!(
        picked(&app),
        [c, e, b1, d],
        "the slots' own panes are not listed"
    );
    // Nor is one closing out of sight, which choosing refuses too.
    app.terminal_close_state.hidden.insert(e);
    app.refresh_palette();
    assert_eq!(picked(&app), [c, b1, d]);
    assert_eq!(app.slot_pick_placement(Pick::Replace(a1), e), None);
    assert!(app.status.take().is_some(), "with the reason");
    app.terminal_close_state.hidden.remove(&e);
    app.refresh_palette();

    choose(&mut app, Pick::Replace(a1), d);
    assert_eq!(app.slots_ui.slots.cards(), [d, a2], "d takes a1's slot");
    assert_eq!(strip(&app), [d, a2]);
    assert_eq!(app.workspace.focused(), Some(d));
    assert_eq!(
        app.durable.active_channel,
        Some(second),
        "the channel follows the pane swapped in"
    );
    assert_eq!(app.slots_ui.recent_panes.first(), Some(&d));
    assert!(app.palette_surface().is_none(), "the picker closes");
    assert_eq!(
        app.settings.palette_recents.first(),
        Some(&format!("pane:{d}"))
    );
    // The pane it replaced stays open in its channel.
    assert!(is_open(&app, a1));
    assert_eq!(channel_cards(&app, first), [a1, a2]);

    // Add slot chooses a pane for a new last slot.
    drop(app.update(Message::Slots(Action::Pick(Pick::Add))));
    assert!(picked(&app).contains(&a1) && !picked(&app).contains(&d));
    choose(&mut app, Pick::Add, a1);
    assert_eq!(app.slots_ui.slots.cards(), [d, a2, a1]);
    assert_eq!(app.workspace.focused(), Some(a1));
    assert_eq!(app.durable.active_channel, Some(first));
}

#[test]
fn the_slot_picker_keeps_a_refusal_in_the_palette() {
    use super::super::palette_ui::Action as Palette;
    let Fixture {
        mut app,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    app.settings.panes_side_by_side = 2;
    drop(app.update(Message::Slots(Action::Toggle)));
    app.notices.clear();
    // Full: Add slot is not offered, and a picker opened before the limit
    // was reached says why instead of adding one.
    assert!(app.slots_full());
    drop(app.update(Message::Palette(Palette::Close)));
    app.settings.panes_side_by_side = 3;
    drop(app.update(Message::Slots(Action::Pick(Pick::Add))));
    app.settings.panes_side_by_side = 2;
    drop(app.update(Message::Palette(Palette::Submit)));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2]);
    assert!(app.palette_surface().is_some());
    let reason = app.palette_refusal().expect("the palette says why");
    assert!(reason.contains("2 slots"), "{reason}");
    assert_eq!(app.notices.len(), 0, "no banner under the palette");
    drop(app.update(Message::Palette(Palette::Close)));

    // A slot that leaves the workspace while its picker is open closes the
    // stale picker cleanly instead of stranding the user in a broken list.
    drop(app.update(Message::Slots(Action::Pick(Pick::Replace(a2)))));
    assert!(app.palette_surface().is_some());
    drop(app.update(Message::Slots(Action::Remove(a2))));
    assert_eq!(app.slots_ui.slots.cards(), [a1]);
    assert!(
        app.palette_surface().is_none(),
        "removing the targeted slot closes the stale slot picker"
    );

    // Even a raced Choose targeting a slot that has already left (or after
    // leaving workspace slots) closes cleanly without leaving a stale notice.
    choose(&mut app, Pick::Replace(a2), b1);
    assert_eq!(app.slots_ui.slots.cards(), [a1]);
    assert!(app.palette_surface().is_none());
    assert!(app.status.is_none());
    assert!(app.palette_refusal().is_none());

    // Leaving workspace slots while a slot picker is open closes it, and
    // reconcile_slots returns Some when closing a stale picker even if the
    // workspace strip order already matches slots.cards().
    drop(app.update(Message::Slots(Action::Pick(Pick::Replace(a1)))));
    assert!(app.palette_surface().is_some());
    app.slots_ui.installed = false;
    app.slots_ui.slots.set_active(false);
    // A raced Choose after leaving workspace slots closes cleanly without
    // leaving a stale "Choose another." refusal notice even for a closed pane.
    choose(&mut app, Pick::Add, CardId::new());
    assert!(app.palette_surface().is_none());
    assert!(app.status.is_none());
    assert!(app.palette_refusal().is_none());

    // Re-enter to verify reconcile_slots returns Some when closing a stale picker.
    app.slots_ui.installed = true;
    app.slots_ui.slots.set_active(true);
    drop(app.update(Message::Slots(Action::Pick(Pick::Replace(a1)))));
    assert!(app.palette_surface().is_some());
    app.slots_ui.installed = false;
    app.slots_ui.slots.set_active(false);
    assert!(
        app.reconcile_slots().is_some(),
        "reconcile_slots returns the close task when closing a stale slot picker"
    );
    assert!(app.palette_surface().is_none());
}

fn buttons(app: &Cagents) -> Vec<String> {
    use super::super::tests::{accessible_nodes, headless_renderer};
    accessible_nodes(
        &mut app.view(),
        &headless_renderer(),
        iced::Size::new(1200.0, 800.0),
    )
    .iter()
    .filter(|node| node.node().role() == iced_accessibility::accesskit::Role::Button)
    .filter_map(|node| node.node().label().map(str::to_owned))
    .collect()
}

#[test]
fn each_slot_offers_replace_and_an_empty_workspace_offers_its_first_pane() {
    let Fixture {
        mut app, a1, a2, ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    let shown = buttons(&app);
    for expected in [
        "Choose another pane for slot 1",
        "Choose another pane for slot 2",
        "Add slot",
    ] {
        assert!(
            shown.iter().any(|label| label == expected),
            "{expected}: {shown:?}"
        );
    }
    drop(app.update(Message::Slots(Action::Remove(a1))));
    drop(app.update(Message::Slots(Action::Remove(a2))));
    assert!(app.slots_shown() && app.slots_ui.slots.cards().is_empty());
    let shown = buttons(&app);
    assert!(shown.iter().any(|label| label == "Add slot"), "{shown:?}");
    assert!(
        !shown.iter().any(|label| label == "New chat"),
        "not the channel's own empty page: {shown:?}"
    );
    drop(app.update(Message::Slots(Action::Pick(Pick::Add))));
    assert_eq!(picked(&app).len(), 3);
}

#[test]
fn opening_a_channel_with_no_open_pane_in_the_workspace_says_so() {
    let Fixture {
        mut app,
        second,
        a1,
        a2,
        ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    app.notices.clear();
    Arc::make_mut(&mut app.durable)
        .channels
        .iter_mut()
        .find(|channel| channel.id == second)
        .unwrap()
        .cards
        .clear();
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a1, a2]);
    let entry = app
        .notices
        .recent()
        .next()
        .expect("the open says why nothing came");
    assert!(
        entry
            .notice
            .message
            .contains("\u{201c}Second\u{201d} has no open panes"),
        "{}",
        entry.notice.message
    );
    assert_eq!(entry.expires_at, None, "a refusal waits to be read");
    // A channel with a pane open brings it, with nothing to say.
    app.notices.clear();
    let first = app.durable.channels[0].id;
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: first,
    })));
    assert_eq!(app.notices.len(), 0);
}

#[test]
fn an_empty_workspace_stays_empty_when_a_channel_with_no_open_pane_opens() {
    let Fixture {
        mut app,
        second,
        a1,
        a2,
        ..
    } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Slots(Action::Remove(a1))));
    drop(app.update(Message::Slots(Action::Remove(a2))));
    app.notices.clear();
    Arc::make_mut(&mut app.durable)
        .channels
        .iter_mut()
        .find(|channel| channel.id == second)
        .unwrap()
        .cards
        .clear();
    let cards = app.durable.cards.len();
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    assert!(app.slots_ui.slots.cards().is_empty());
    assert_eq!(
        app.durable.cards.len(),
        cards,
        "no pane starts to contradict the notice"
    );
    assert!(
        app.notices
            .recent()
            .next()
            .is_some_and(|entry| entry.notice.message.contains("has no open panes")),
        "the open says why nothing came"
    );
}

#[test]
fn slot_corner_actions_expose_replace_open_in_home_remove_and_picker_target_state() {
    let Fixture {
        mut app,
        a1,
        a2,
        _directory: directory,
        ..
    } = fixture(true);
    let elsewhere_path = directory.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere_path).unwrap();
    let elsewhere = terminal(&elsewhere_path);
    let elsewhere_id = elsewhere.id;
    Arc::make_mut(&mut app.durable).cards.push(elsewhere);

    app.slots_ui.slots = slots(&[a1, a2, elsewhere_id]);
    app.slots_ui.slots.set_active(false);
    drop(app.update(Message::Slots(Action::Toggle)));

    let p1 = app.slot_corner_props(a1);
    assert_eq!(p1.slot, 0);
    assert_eq!(p1.home_label, Some("Open in its channel"));
    assert!(!p1.picker_target);

    let p3 = app.slot_corner_props(elsewhere_id);
    assert_eq!(p3.slot, 2);
    assert_eq!(p3.home_label, None);
    assert!(!p3.picker_target);

    // Opening the slot picker to replace a1 marks ONLY a1 as the picker target.
    drop(app.update(Message::Slots(Action::Pick(Pick::Replace(a1)))));
    assert!(app.slot_corner_props(a1).picker_target);
    assert!(!app.slot_corner_props(a2).picker_target);
    drop(app.update(Message::Palette(palette_ui::Action::Close)));
    assert!(!app.slot_corner_props(a1).picker_target);

    // Slot 1 and Slot 2 (both in channels) expose Choose another pane, Open in
    // its channel, and Remove from workspace in the accessibility tree, and the
    // tab menu + command palette expose all three with plain words.
    drop(app.update(Message::Slots(Action::Remove(elsewhere_id))));
    let shown = buttons(&app);
    for expected in [
        "Choose another pane for slot 1",
        "Open in its channel (slot 1)",
        "Remove slot 1 from workspace",
        "Choose another pane for slot 2",
        "Open in its channel (slot 2)",
        "Remove slot 2 from workspace",
    ] {
        assert!(
            shown.iter().any(|label| label == expected),
            "missing {expected} in {shown:?}"
        );
    }

    // Command palette offers all three actions for the focused workspace slot.
    drop(app.update(Message::Palette(palette_ui::Action::Open)));
    let entries = app.palette_entries();
    let labels: Vec<&str> = entries.iter().map(|(label, _, _)| label.as_str()).collect();
    for expected in [
        "Choose another pane for this slot",
        "Open in its channel",
        "Remove from workspace",
    ] {
        assert!(
            labels.contains(&expected),
            "missing palette command {expected:?} in {labels:?}"
        );
    }

    // Executing "Choose another pane for this slot" from the open command
    // palette must transition directly into the slot picker rather than being
    // blocked by the palette's own open state.
    let pick_entry = entries
        .into_iter()
        .find(|(label, _, _)| label == "Choose another pane for this slot")
        .expect("choose-another-pane palette entry")
        .2;
    drop(app.update(Message::Palette(palette_ui::Action::Run(
        palette_ui::MessageBox(Box::new(pick_entry)),
    ))));
    // `fixture(true)` opens with `a2` focused, so the palette's "this slot"
    // action targets `a2`.
    assert_eq!(app.slot_picker_target(), Some(a2));
    assert!(app.palette_surface().is_some());
    assert!(app.slot_corner_props(a2).picker_target);
    assert!(!app.slot_corner_props(a1).picker_target);
}

#[test]
fn slot_picker_deduplicates_matching_channel_names_and_empty_workspace_offers_quick_add() {
    let Fixture {
        mut app,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    // Give b1 a title matching its channel ("Second") to ensure the picker
    // shows "Second · alpha" rather than "Second · Second · alpha".
    app.chrome_ui.user_titles.insert(b1, "Second".into());
    app.chrome_ui.user_titles.insert(a1, "Build shell".into());
    drop(app.update(Message::Slots(Action::Toggle)));

    drop(app.update(Message::Slots(Action::Pick(Pick::Add))));
    let labels: Vec<String> = app
        .palette_entries()
        .into_iter()
        .map(|(label, _, _)| label)
        .collect();
    assert_eq!(labels, vec!["Second \u{b7} alpha"]);
    drop(app.update(Message::Palette(super::super::palette_ui::Action::Close)));

    // Remove all slots: empty workspace lists open panes for quick add and
    // keeps distinct channel/project origins formatted cleanly.
    drop(app.update(Message::Slots(Action::Remove(a1))));
    drop(app.update(Message::Slots(Action::Remove(a2))));
    assert_eq!(
        app.slot_origin_summary(a1, "Build shell").as_deref(),
        Some("First / alpha")
    );
    assert_eq!(
        app.slot_origin_summary(b1, "Second").as_deref(),
        Some("alpha")
    );
    let shown = buttons(&app);
    assert!(
        shown
            .iter()
            .any(|label| label == "Add Second (alpha) to workspace"),
        "expected quick-add row in {shown:?}"
    );
    assert!(
        shown
            .iter()
            .any(|label| label == "Add Build shell (First / alpha) to workspace"),
        "expected quick-add row in {shown:?}"
    );
}

#[test]
fn narrow_workspace_compacts_add_slot_control_while_preserving_its_accessible_name() {
    let Fixture { mut app, .. } = fixture(true);
    drop(app.update(Message::Slots(Action::Toggle)));

    app.workspace.resize_viewport(1400.0);
    assert!(!app.slots_add_compact());
    assert!(buttons(&app).iter().any(|label| label == "Add slot"));

    // Below 1100px, Add slot compacts to its icon and keeps its accessible
    // name, and the title bar still shows it.
    for width in [1050.0, 900.0] {
        app.workspace.resize_viewport(width);
        assert!(app.slots_add_compact());
        assert!(!app.titlebar_overflow_folded());
        assert!(buttons(&app).iter().any(|label| label == "Add slot"));
    }

    // Where the tabs need the room, it folds into the overflow menu.
    app.workspace.resize_viewport(400.0);
    assert!(app.titlebar_overflow_folded());
    assert!(
        buttons(&app)
            .iter()
            .any(|label| label == "More window tools")
    );
}

struct ThreeWorktreeSlotsFixture {
    app: Cagents,
    saved_view: String,
    ch_1: ChannelId,
    card_1: CardId,
    card_2: CardId,
    card_3: CardId,
    wt1: PathBuf,
    wt3: PathBuf,
    _directory: tempfile::TempDir,
}

fn three_worktree_slots_fixture() -> ThreeWorktreeSlotsFixture {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let wt1 = root.join("alpha-main");
    let wt2 = root.join("alpha-wt2");
    let wt3 = root.join("alpha-wt3");
    let repository = wt1.join(".git");
    std::fs::create_dir_all(&repository).unwrap();
    for (name, path) in [("wt2", &wt2), ("wt3", &wt3)] {
        std::fs::create_dir_all(path).unwrap();
        let administrative = repository.join("worktrees").join(name);
        std::fs::create_dir_all(&administrative).unwrap();
        std::fs::write(
            administrative.join("gitdir"),
            format!("{}\n", path.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            path.join(".git"),
            format!("gitdir: {}\n", administrative.display()),
        )
        .unwrap();
    }
    let mut app = super::super::tests::context_inspector_test_app(false);
    let project = ProjectId::new();
    let worktree = |path: &Path, branch: &str| {
        SidebarWorktree::new(
            WorktreeId::new(),
            path.to_path_buf(),
            Some(branch.into()),
            false,
            false,
            None,
            None,
            None,
        )
    };
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project,
        RepositoryId::new(),
        "alpha".into(),
        repository,
        vec![
            worktree(&wt1, "main"),
            worktree(&wt2, "wt2"),
            worktree(&wt3, "wt3"),
        ],
        Vec::new(),
    )];
    app.settings.set_experiment(Experiment::WorkspaceView, true);
    app.settings.panes_side_by_side = 3;

    let [card_1, card_2, card_3] = [terminal(&wt1), terminal(&wt2), terminal(&wt3)];
    let [card_1_id, card_2_id, card_3_id] = [card_1.id, card_2.id, card_3.id];
    let [ch_1, ch_2, ch_3] = [ChannelId::new(), ChannelId::new(), ChannelId::new()];
    let channel =
        |id, ordinal, title: &str, card: CardId, checkout: Option<&Path>| ProjectChannel {
            id,
            project_id: project,
            title: title.into(),
            title_source: Default::default(),
            ordinal,
            shared: false,
            focused: Some(card),
            cards: vec![card],
            checkout: checkout.map(Path::to_path_buf),
        };
    let durable = Arc::make_mut(&mut app.durable);
    durable.channels = vec![
        channel(ch_1, 0, "One", card_1_id, None),
        channel(ch_2, 1, "Two", card_2_id, Some(wt2.as_path())),
        channel(ch_3, 2, "Three", card_3_id, Some(wt3.as_path())),
    ];
    durable.active_channel = Some(ch_1);
    durable.active_worktree = Some(wt1.clone());
    durable.focused = Some(card_1_id);
    durable.cards = vec![card_1, card_2, card_3].into();

    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1200.0);
    drop(app.restore_window_view(None, None));
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
        SelectionRow::Channel(ch_2),
    ))));
    drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
        SelectionRow::Channel(ch_3),
    ))));
    // Return active_channel to ch_1 while keeping all three slots, then focus slot 3.
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: ch_1,
    })));
    drop(app.update(Message::FocusCard(card_3_id)));
    assert!(app.slots_shown());
    assert_eq!(
        app.slots_ui.slots.cards(),
        [card_1_id, card_2_id, card_3_id]
    );
    assert_eq!(app.durable.active_channel, Some(ch_1));
    assert_eq!(app.workspace.focused(), Some(card_3_id));
    assert_eq!(app.durable.focused, Some(card_3_id));
    assert_eq!(
        app.sidebar_state
            .active_worktree()
            .map(|key| key.canonical_path.as_path()),
        Some(wt3.as_path())
    );

    let mut sidebar = serde_json::to_value(app.sidebar_state.saved_view()).unwrap();
    sidebar["files_query"] = serde_json::json!("slot-three");
    sidebar["changes_tab"] = serde_json::json!("History");
    sidebar["expanded_directories"] = serde_json::json!(["src"]);
    sidebar["toggled_sections"] = serde_json::json!(["Untracked"]);
    app.sidebar_state
        .restore_view(serde_json::from_value(sidebar).unwrap());

    let saved_view = serde_json::to_string(&app.capture_window_view()).unwrap();
    ThreeWorktreeSlotsFixture {
        app,
        saved_view,
        ch_1,
        card_1: card_1_id,
        card_2: card_2_id,
        card_3: card_3_id,
        wt1,
        wt3,
        _directory: directory,
    }
}

#[test]
fn restarting_in_workspace_preserves_focused_slot_and_worktree_panel_state() {
    let ThreeWorktreeSlotsFixture {
        app,
        saved_view,
        ch_1,
        card_1,
        card_2,
        card_3,
        wt3,
        ..
    } = three_worktree_slots_fixture();
    let view: WindowView = serde_json::from_str(&saved_view).unwrap();

    let mut restored = super::super::tests::context_inspector_test_app(false);
    restored.sidebar_model = app.sidebar_model.clone();
    restored.settings = app.settings.clone();
    restored.durable = Arc::clone(&app.durable);
    restored.workspace = Cagents::rebuild_workspace(&restored.durable);
    restored.workspace.resize_viewport(1200.0);
    drop(restored.restore_window_view(Some(view), None));

    assert!(restored.slots_shown());
    assert_eq!(strip(&restored), [card_1, card_2, card_3]);
    assert_eq!(restored.durable.active_channel, Some(ch_1));
    assert_eq!(restored.workspace.focused(), Some(card_3));
    assert_eq!(restored.durable.focused, Some(card_3));
    assert_eq!(restored.slots_target(), Some(card_3));
    assert_eq!(
        restored
            .sidebar_state
            .active_worktree()
            .map(|key| key.canonical_path.as_path()),
        Some(wt3.as_path())
    );
    assert_eq!(restored.sidebar_state.files_query(), "slot-three");
    assert_eq!(
        restored.sidebar_state.changes_tab(),
        sidebar::ChangesTab::History
    );
    assert_eq!(restored.sidebar_state.expanded_display_paths(), ["src"]);
    assert_eq!(
        serde_json::to_value(restored.sidebar_state.saved_view()).unwrap()["toggled_sections"],
        serde_json::json!(["Untracked"])
    );
}

#[test]
fn restarting_in_workspace_falls_back_cleanly_when_saved_focus_is_unavailable_or_slots_are_disabled()
 {
    let ThreeWorktreeSlotsFixture {
        app,
        saved_view,
        ch_1,
        card_1,
        card_2,
        card_3,
        wt1,
        ..
    } = three_worktree_slots_fixture();

    // Closed focused slot drops out of the workspace, falls back to slot 1,
    // and does not leak WT 3's panel state onto WT 1.
    let mut closed_focus = super::super::tests::context_inspector_test_app(false);
    closed_focus.sidebar_model = app.sidebar_model.clone();
    closed_focus.settings = app.settings.clone();
    closed_focus.durable = Arc::clone(&app.durable);
    Arc::make_mut(&mut closed_focus.durable)
        .cards
        .iter_mut()
        .find(|card| card.id == card_3)
        .unwrap()
        .existence = Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: None,
        },
    };
    closed_focus.workspace = Cagents::rebuild_workspace(&closed_focus.durable);
    closed_focus.workspace.resize_viewport(1200.0);
    let view: WindowView = serde_json::from_str(&saved_view).unwrap();
    drop(closed_focus.restore_window_view(Some(view), None));
    assert!(closed_focus.slots_shown());
    assert_eq!(closed_focus.slots_ui.slots.cards(), [card_1, card_2]);
    assert_eq!(strip(&closed_focus), [card_1, card_2]);
    assert_eq!(closed_focus.workspace.focused(), Some(card_1));
    assert_eq!(closed_focus.durable.focused, Some(card_1));
    assert_eq!(
        closed_focus
            .sidebar_state
            .active_worktree()
            .map(|key| key.canonical_path.as_path()),
        Some(wt1.as_path())
    );
    assert_eq!(closed_focus.sidebar_state.files_query(), "");
    assert_eq!(
        closed_focus.sidebar_state.changes_tab(),
        sidebar::ChangesTab::default()
    );
    assert!(
        closed_focus
            .sidebar_state
            .expanded_display_paths()
            .is_empty()
    );

    // Open saved_focused outside any restored slot falls back to slot 1.
    let mut unslotted_focus = super::super::tests::context_inspector_test_app(false);
    unslotted_focus.sidebar_model = app.sidebar_model.clone();
    unslotted_focus.settings = app.settings.clone();
    unslotted_focus.durable = Arc::clone(&app.durable);
    let outside = terminal(&wt1);
    let outside_id = outside.id;
    let durable = Arc::make_mut(&mut unslotted_focus.durable);
    durable.cards.push(outside);
    durable.focused = Some(outside_id);
    unslotted_focus.workspace = Cagents::rebuild_workspace(&unslotted_focus.durable);
    unslotted_focus.workspace.resize_viewport(1200.0);
    let view: WindowView = serde_json::from_str(&saved_view).unwrap();
    drop(unslotted_focus.restore_window_view(Some(view), None));
    assert!(unslotted_focus.slots_shown());
    assert_eq!(strip(&unslotted_focus), [card_1, card_2, card_3]);
    assert_eq!(unslotted_focus.workspace.focused(), Some(card_1));
    assert_eq!(unslotted_focus.durable.focused, Some(card_1));

    // With the workspace experiment disabled, restore falls back to active_channel
    // and drops WT 3's panel state rather than applying it to WT 1.
    let mut non_slots = super::super::tests::context_inspector_test_app(false);
    non_slots.sidebar_model = app.sidebar_model.clone();
    non_slots.settings = app.settings.clone();
    non_slots
        .settings
        .set_experiment(Experiment::WorkspaceView, false);
    non_slots.durable = Arc::clone(&app.durable);
    non_slots.workspace = Cagents::rebuild_workspace(&non_slots.durable);
    non_slots.workspace.resize_viewport(1200.0);
    let view: WindowView = serde_json::from_str(&saved_view).unwrap();
    drop(non_slots.restore_window_view(Some(view), None));
    assert!(!non_slots.slots_shown());
    assert_eq!(non_slots.durable.active_channel, Some(ch_1));
    assert_eq!(strip(&non_slots), [card_1]);
    assert_eq!(non_slots.workspace.focused(), Some(card_1));
    assert_eq!(
        non_slots
            .sidebar_state
            .active_worktree()
            .map(|key| key.canonical_path.as_path()),
        Some(wt1.as_path())
    );
    assert_eq!(non_slots.sidebar_state.files_query(), "");
    assert_eq!(
        non_slots.sidebar_state.changes_tab(),
        sidebar::ChangesTab::default()
    );
    assert!(non_slots.sidebar_state.expanded_display_paths().is_empty());
}

fn repository_browser_card(project: ProjectId, worktree: &Path) -> CardState {
    CardState {
        id: CardId::new(),
        generation: 0,
        title: "Repository".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::Repository(RepositoryView {
            selected_file: None,
            project,
            repository: worktree.to_path_buf(),
            worktree: worktree.to_path_buf(),
            reveal: None,
        }),
    }
}

#[test]
fn opening_from_non_active_channel_inspector_in_slots_reuses_its_dirty_editor() {
    let Fixture {
        mut app,
        first,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    let root = app.active_workspace.clone().unwrap();
    let project = app.sidebar_model.projects[0].id;
    let key = app.sidebar_model.worktree_at(&root).unwrap();

    // Add a repository browser with unsaved edits on `notes.txt` to Channel B.
    let editor_card = repository_browser_card(project, &root);
    let b_editor = editor_card.id;
    let CardKind::Repository(editor_view) = editor_card.kind.clone() else {
        unreachable!("repository card");
    };
    {
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(editor_card);
        durable
            .channels
            .iter_mut()
            .find(|channel| channel.id == second)
            .unwrap()
            .cards
            .push(b_editor);
    }
    app.index_cards();
    let mut dirty = RepositoryRuntime::dirty_fixture(b_editor);
    dirty.descriptor = editor_view;
    app.cards
        .insert(b_editor, CardRuntime::Repository(Box::new(dirty)));

    // Workspace shows Slot 0 = a2 (Channel A, active & focused), Slot 1 = b1 (Channel B).
    app.settings.panes_side_by_side = 3;
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Slots(Action::Remove(a1))));
    drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
        SelectionRow::Channel(second),
    ))));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: first,
    })));
    assert!(app.slots_shown());
    assert_eq!(app.durable.active_channel, Some(first));
    assert_eq!(app.slots_ui.slots.cards(), [a2, b1]);
    assert_eq!(app.workspace.focused(), Some(a2));

    app.sidebar_model.source_control = Some(SourceControlModel::ready(
        key.clone(),
        &sidebar::test_support::snapshot(),
    ));

    // Clicking `notes.txt` in b1's inspector reuses Channel B's offscreen dirty
    // editor in b1's slot without spawning a duplicate or touching Channel A.
    drop(app.update(Message::InspectorSidebar(
        b1,
        SidebarAction::OpenFile {
            key: key.clone(),
            path: RepoPath::parse("notes.txt").unwrap(),
        },
    )));
    assert_eq!(app.slots_ui.slots.cards(), [a2, b_editor]);
    assert_eq!(strip(&app), [a2, b_editor]);
    assert_eq!(app.workspace.focused(), Some(b_editor));
    assert_eq!(channel_cards(&app, first), [a1, a2]);
    assert_eq!(channel_cards(&app, second), [b1, b_editor]);
    assert!(app.pending_panel_open.is_none());
    let Some(CardRuntime::Repository(runtime)) = app.cards.get(&b_editor) else {
        panic!("dirty editor remains attached");
    };
    assert!(runtime.is_dirty());
    assert!(runtime.blocks_navigation());

    // When Channel B's dirty editor is already in another slot, clicking its
    // diff in b1's inspector focuses that existing slot instead of duplicating.
    drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
        SelectionRow::Card(b1),
    ))));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: first,
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a2, b_editor, b1]);
    assert_eq!(app.durable.active_channel, Some(first));
    assert_eq!(app.workspace.focused(), Some(a2));

    app.sidebar_model.source_control = Some(SourceControlModel::ready(
        key.clone(),
        &sidebar::test_support::snapshot(),
    ));
    drop(app.update(Message::InspectorSidebar(
        b1,
        SidebarAction::OpenChange {
            key,
            path: RepoPath::parse("notes.txt").unwrap(),
            area: ChangeArea::Untracked,
        },
    )));
    assert_eq!(app.slots_ui.slots.cards(), [a2, b_editor, b1]);
    assert_eq!(app.workspace.focused(), Some(b_editor));
    assert_eq!(channel_cards(&app, first), [a1, a2]);
    assert_eq!(channel_cards(&app, second), [b1, b_editor]);
    let Some(CardRuntime::Repository(runtime)) = app.cards.get(&b_editor) else {
        panic!("dirty editor remains attached");
    };
    assert!(runtime.is_dirty());
}

#[test]
fn opening_new_file_and_diff_from_non_active_channel_inspector_files_in_that_channel() {
    let Fixture {
        mut app,
        first,
        second,
        a1,
        a2,
        b1,
        ..
    } = fixture(true);
    let root = app.active_workspace.clone().unwrap();
    let project = app.sidebar_model.projects[0].id;
    let key = app.sidebar_model.worktree_at(&root).unwrap();

    // Channel A already has a clean repository browser on the same worktree;
    // Channel B's inspector must neither hijack it nor file new panes into Channel A.
    let a_repo_card = repository_browser_card(project, &root);
    let a_repo = a_repo_card.id;
    let CardKind::Repository(a_repo_view) = a_repo_card.kind.clone() else {
        unreachable!("repository card");
    };
    {
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(a_repo_card);
        durable
            .channels
            .iter_mut()
            .find(|channel| channel.id == first)
            .unwrap()
            .cards
            .push(a_repo);
    }
    app.index_cards();
    app.cards.insert(
        a_repo,
        CardRuntime::Repository(Box::new(RepositoryRuntime::file_list_fixture(
            a_repo_view,
            &["README.md", "src/app.rs", "notes.txt"],
        ))),
    );

    app.settings.panes_side_by_side = 3;
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Slots(Action::Remove(a1))));
    drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
        SelectionRow::Channel(second),
    ))));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: first,
    })));
    assert_eq!(app.durable.active_channel, Some(first));
    assert_eq!(app.slots_ui.slots.cards(), [a2, b1]);
    assert_eq!(app.workspace.focused(), Some(a2));

    app.sidebar_model.source_control = Some(SourceControlModel::ready(
        key.clone(),
        &sidebar::test_support::snapshot(),
    ));

    // Step 1: Opening a file from b1's inspector creates a browser in Channel B
    // and places it in b1's slot, leaving Channel A and Slot 0 untouched.
    drop(app.update(Message::InspectorSidebar(
        b1,
        SidebarAction::OpenFile {
            key: key.clone(),
            path: RepoPath::parse("README.md").unwrap(),
        },
    )));
    let b_repo = app.workspace.focused().expect("opened browser is focused");
    assert_ne!(b_repo, a_repo);
    assert_ne!(b_repo, a2);
    assert_ne!(b_repo, b1);
    assert_eq!(app.slots_ui.slots.cards(), [a2, b_repo]);
    assert_eq!(strip(&app), [a2, b_repo]);
    assert_eq!(channel_cards(&app, first), [a1, a2, a_repo]);
    assert_eq!(channel_cards(&app, second), [b1, b_repo]);
    assert_eq!(
        app.pending_panel_open.as_ref().map(|open| open.card),
        Some(b_repo)
    );

    // Step 2: Clicking a diff from b_repo's own inspector reuses b_repo in place.
    app.sidebar_model.source_control = Some(SourceControlModel::ready(
        key.clone(),
        &sidebar::test_support::snapshot(),
    ));
    drop(app.update(Message::InspectorSidebar(
        b_repo,
        SidebarAction::OpenChange {
            key: key.clone(),
            path: RepoPath::parse("src/app.rs").unwrap(),
            area: ChangeArea::Staged,
        },
    )));
    assert_eq!(app.slots_ui.slots.cards(), [a2, b_repo]);
    assert_eq!(app.workspace.focused(), Some(b_repo));
    assert_eq!(channel_cards(&app, first), [a1, a2, a_repo]);
    assert_eq!(channel_cards(&app, second), [b1, b_repo]);

    // Step 3: Returning Slot 1 to b1 and clicking a diff again in b1's inspector
    // reuses Channel B's existing browser instead of spawning a duplicate.
    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card: b1 })));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: first,
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a2, b1]);
    assert_eq!(app.workspace.focused(), Some(a2));

    app.sidebar_model.source_control = Some(SourceControlModel::ready(
        key.clone(),
        &sidebar::test_support::snapshot(),
    ));
    drop(app.update(Message::InspectorSidebar(
        b1,
        SidebarAction::OpenChange {
            key: key.clone(),
            path: RepoPath::parse("notes.txt").unwrap(),
            area: ChangeArea::Untracked,
        },
    )));
    assert_eq!(app.slots_ui.slots.cards(), [a2, b_repo]);
    assert_eq!(app.workspace.focused(), Some(b_repo));
    assert_eq!(channel_cards(&app, first), [a1, a2, a_repo]);
    assert_eq!(channel_cards(&app, second), [b1, b_repo]);

    // Step 4: Even after `b_repo` is released while offscreen, clicking its
    // file in `b1`'s inspector reuses and re-attaches `b_repo` without a
    // redundant `RefreshFiles`.
    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card: b1 })));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: first,
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a2, b1]);
    app.cards.remove(&b_repo);
    Arc::make_mut(&mut app.durable)
        .repository_navigation
        .insert(
            b_repo,
            crate::model::RepositoryNavigation {
                project,
                worktree: root,
                selected_file: Some(PathBuf::from("README.md")),
                editor: None,
            },
        );
    app.sidebar_model.source_control = Some(SourceControlModel::ready(
        key.clone(),
        &sidebar::test_support::snapshot(),
    ));
    let task = app.update(Message::InspectorSidebar(
        b1,
        SidebarAction::OpenFile {
            key,
            path: RepoPath::parse("README.md").unwrap(),
        },
    ));
    assert_eq!(app.slots_ui.slots.cards(), [a2, b_repo]);
    assert_eq!(app.workspace.focused(), Some(b_repo));
    assert_eq!(channel_cards(&app, first), [a1, a2, a_repo]);
    assert_eq!(channel_cards(&app, second), [b1, b_repo]);
    assert!(matches!(
        app.cards.get(&b_repo),
        Some(CardRuntime::Repository(_))
    ));
    assert_eq!(
        app.pending_panel_open.as_ref().map(|open| open.card),
        Some(b_repo)
    );
    // The browser reads its files on the runtime.
    let executor = super::super::tests::current_thread_runtime();
    let _entered = executor.enter();
    let messages = super::super::tests::ready_app_messages(task);
    assert!(
        !messages.iter().any(|message| matches!(
            message,
            Message::Repository(RepositoryAction::RefreshFiles { card }) if *card == b_repo
        )),
        "re-attaching a released browser uses initial_load rather than a redundant RefreshFiles"
    );
}

#[test]
fn opening_from_secondary_worktree_inspector_in_slots_reuses_and_files_in_its_channel() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let wt_a = root.join("alpha-main");
    let wt_b = root.join("alpha-feature");
    let repository = wt_a.join(".git");
    std::fs::create_dir_all(&repository).unwrap();
    std::fs::create_dir_all(&wt_b).unwrap();
    let administrative = repository.join("worktrees").join("feature");
    std::fs::create_dir_all(&administrative).unwrap();
    std::fs::write(
        administrative.join("gitdir"),
        format!("{}\n", wt_b.join(".git").display()),
    )
    .unwrap();
    std::fs::write(
        wt_b.join(".git"),
        format!("gitdir: {}\n", administrative.display()),
    )
    .unwrap();

    let mut app = super::super::tests::context_inspector_test_app(false);
    let project = ProjectId::new();
    let make_wt = |path: &Path, branch: &str| {
        SidebarWorktree::new(
            WorktreeId::new(),
            path.to_path_buf(),
            Some(branch.into()),
            false,
            false,
            None,
            None,
            None,
        )
    };
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project,
        RepositoryId::new(),
        "alpha".into(),
        repository,
        vec![make_wt(&wt_a, "main"), make_wt(&wt_b, "feature")],
        Vec::new(),
    )];
    app.settings.set_experiment(Experiment::WorkspaceView, true);

    let card_a = terminal(&wt_a);
    let card_b = terminal(&wt_b);
    let b_editor_card = repository_browser_card(project, &wt_b);
    let [a_id, b_id, b_editor] = [card_a.id, card_b.id, b_editor_card.id];
    let CardKind::Repository(b_editor_view) = b_editor_card.kind.clone() else {
        unreachable!("repository card");
    };
    let [ch_a, ch_b] = [ChannelId::new(), ChannelId::new()];
    {
        let durable = Arc::make_mut(&mut app.durable);
        durable.channels = vec![
            ProjectChannel {
                id: ch_a,
                project_id: project,
                title: "Main".into(),
                title_source: Default::default(),
                ordinal: 0,
                shared: false,
                focused: Some(a_id),
                cards: vec![a_id],
                checkout: None,
            },
            ProjectChannel {
                id: ch_b,
                project_id: project,
                title: "Feature".into(),
                title_source: Default::default(),
                ordinal: 1,
                shared: false,
                focused: Some(b_id),
                cards: vec![b_id, b_editor],
                checkout: Some(wt_b.clone()),
            },
        ];
        durable.active_channel = Some(ch_a);
        durable.active_worktree = Some(wt_a.clone());
        durable.focused = Some(a_id);
        durable.cards = vec![card_a, card_b, b_editor_card].into();
    }
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1800.0);
    app.index_cards();
    let mut dirty = RepositoryRuntime::dirty_fixture(b_editor);
    dirty.descriptor = b_editor_view;
    app.cards
        .insert(b_editor, CardRuntime::Repository(Box::new(dirty)));
    drop(app.restore_window_view(None, None));

    // Enter workspace with Slot 0 = a_id (Channel A, active & focused), Slot 1 = b_id (Channel B).
    drop(app.update(Message::Slots(Action::Toggle)));
    drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
        SelectionRow::Channel(ch_b),
    ))));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: ch_a,
    })));
    assert_eq!(app.durable.active_channel, Some(ch_a));
    assert_eq!(app.slots_ui.slots.cards(), [a_id, b_id]);
    assert_eq!(app.workspace.focused(), Some(a_id));

    let key_a = app.sidebar_model.worktree_at(&wt_a).unwrap();
    let key_b = app.sidebar_model.worktree_at(&wt_b).unwrap();
    let snap = sidebar::test_support::snapshot();
    app.context_sections
        .set_open(context_sections::Section::Workspace, true);
    // The focused pane's inspector holds source control, which leaves b_id's
    // the secondary one. Open alone, b_id's would hold it.
    app.open_pane_inspector_now(a_id);
    app.open_pane_inspector_now(b_id);
    app.sync_pane_inspectors();
    drop(app.rebind_source_control());
    app.sidebar_model.source_control = Some(SourceControlModel::ready(key_a.clone(), &snap));
    app.inspector_sources.entries.insert(
        key_b.clone(),
        source_control_ui::SecondarySource {
            model: SourceControlModel::ready(key_b.clone(), &snap),
            generation: 1,
            cancel: None,
            dirty: false,
            read_for: None,
        },
    );

    // Clicking the dirty file in b_id's secondary inspector reuses b_editor.
    drop(app.update(Message::InspectorSidebar(
        b_id,
        SidebarAction::OpenFile {
            key: key_b.clone(),
            path: RepoPath::parse("notes.txt").unwrap(),
        },
    )));
    assert_eq!(app.slots_ui.slots.cards(), [a_id, b_editor]);
    assert_eq!(app.workspace.focused(), Some(b_editor));
    assert_eq!(channel_cards(&app, ch_a), [a_id]);
    assert_eq!(channel_cards(&app, ch_b), [b_id, b_editor]);

    // Swapping Slot 1 back to b_id and opening a different staged diff opens a
    // new pane filed in Channel B (leaving b_editor dirty and Channel A untouched).
    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card: b_id })));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: ch_a,
    })));
    assert_eq!(app.slots_ui.slots.cards(), [a_id, b_id]);
    assert_eq!(app.sidebar_state.active_worktree(), Some(&key_a));
    app.inspector_sources.entries.insert(
        key_b.clone(),
        source_control_ui::SecondarySource {
            model: SourceControlModel::ready(key_b.clone(), &snap),
            generation: 2,
            cancel: None,
            dirty: false,
            read_for: None,
        },
    );
    drop(app.update(Message::InspectorSidebar(
        b_id,
        SidebarAction::OpenChange {
            key: key_b,
            path: RepoPath::parse("src/app.rs").unwrap(),
            area: ChangeArea::Staged,
        },
    )));
    let b_diff = app.workspace.focused().expect("opened diff is focused");
    assert_ne!(b_diff, a_id);
    assert_ne!(b_diff, b_id);
    assert_ne!(b_diff, b_editor);
    assert_eq!(app.slots_ui.slots.cards(), [a_id, b_diff]);
    assert_eq!(channel_cards(&app, ch_a), [a_id]);
    assert_eq!(channel_cards(&app, ch_b), [b_id, b_editor, b_diff]);
    let Some(CardRuntime::Repository(runtime)) = app.cards.get(&b_editor) else {
        panic!("dirty editor remains attached");
    };
    assert!(runtime.is_dirty());
}
