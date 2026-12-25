use super::*;
use crate::terminal::ipc::TerminalDescriptor;

fn fixture() -> (Cagents, CardId, TerminalSession) {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let card = app.durable.cards[0].id;
    let CardKind::Terminal(source) = app.durable.cards[0].kind.clone() else {
        unreachable!()
    };
    app.cards.insert(card, CardRuntime::Loading);
    (app, card, source)
}
fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("saved-terminal-host"),
        boot_id: crate::model::BootId::new("saved-terminal-boot"),
        host_incarnation: crate::model::HostIncarnation::new("saved-terminal-incarnation"),
    }
}
fn descriptor(source: TerminalSession) -> TerminalDescriptor {
    let mut descriptor = TerminalDescriptor::relaunchable(
        source.id,
        source.launch.clone(),
        source.transcript_path.clone(),
    );
    descriptor.session = source;
    descriptor
}
fn exact_live(source: &TerminalSession) -> TerminalSession {
    let mut live = source.clone();
    let proof = proof();
    live.continuity = TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id,
        boot_id: proof.boot_id,
        host_incarnation: proof.host_incarnation,
    };
    live
}
fn pending(app: &mut Cagents, card: CardId, source: &TerminalSession) -> uuid::Uuid {
    assert!(app.prepare_saved_terminal(card, source));
    let entry = app.saved_terminals.entries.get_mut(&card).unwrap();
    entry.authority = crate::agent_execution::Authority::default();
    entry.socket = Ok(Some(
        crate::terminal::ipc::daemon_socket_path().expect("fixture socket address"),
    ));
    let request = entry.request;
    app.begin_terminal_start(card);
    app.saved_terminals.outstanding.insert(request, card);
    request
}
fn complete(
    card: CardId,
    source: TerminalSession,
    request: uuid::Uuid,
    result: Result<Option<StartedTerminal>, String>,
) -> Action {
    Action::Inspected {
        card,
        source: Box::new(source),
        request,
        socket: Some(crate::terminal::ipc::daemon_socket_path().expect("fixture socket address")),
        relaunch: false,
        directory: Directory::Available,
        result: result.map(|started| started.map(Box::new)),
    }
}

/// Settle the actual saved-inspection reducer in a UI state fixture. Tasks
/// are not polled: this models a captured User inspection completion, never a
/// daemon inventory, authority grant, absence receipt, or provider exit.
pub(in crate::app) fn complete_inspection(
    app: &mut Cagents,
    card: CardId,
    result: Result<Option<StartedTerminal>, String>,
) {
    assert!(app.terminal_start_in_flight(card));
    let entry = app.saved_terminals.entries.get_mut(&card).unwrap();
    entry.authority = crate::agent_execution::Authority::default();
    entry.socket = Ok(Some(crate::terminal::ipc::daemon_socket_path().unwrap()));
    let source = entry.source.clone();
    let request = entry.request;
    assert_eq!(app.saved_terminals.active, Some(request));
    assert_eq!(app.saved_terminals.outstanding.get(&request), Some(&card));
    drop(app.update(Message::SavedTerminal(complete(
        card, source, request, result,
    ))));
}

#[test]
fn accepted_saved_attachment_uses_current_exposure_without_waking_offscreen_panes() {
    use crate::terminal_ipc::TerminalVisibility;
    for (initial, current) in [
        (Exposure::Offscreen, Exposure::Offscreen),
        (Exposure::Offscreen, Exposure::Visible),
        (Exposure::Visible, Exposure::Offscreen),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, card, source) = fixture();
        app.set_exposure(card, initial);
        assert!(app.prepare_saved_terminal(card, &source));
        drop(app.inspect_saved_terminal(card));
        assert!(matches!(
            app.lifecycle.state(card),
            Some((_, Residency::Hibernated))
        ));
        // Revealing while inspection is pending cannot launch a duplicate.
        drop(app.reconcile_lifecycle(&HashSet::from([card]), &HashSet::new(), &HashSet::new()));
        assert_eq!(app.terminal_starts_in_flight(), 1);
        app.set_exposure(card, current);
        let surface = crate::app::tests::unconnected_surface(directory.path(), source.id);
        complete_inspection(
            &mut app,
            card,
            Ok(Some(StartedTerminal {
                handle: surface.clone(),
                session: exact_live(&source),
                spawned: false,
                save_failure: None,
            })),
        );
        assert_eq!(app.terminal_starts_in_flight(), 0);
        assert!(app.saved_terminal_current(card).is_none());
        assert_eq!(
            surface.visibility() == TerminalVisibility::Hibernated,
            current == Exposure::Offscreen
        );
        assert_eq!(
            matches!(app.lifecycle.state(card), Some((_, Residency::Hibernated))),
            current == Exposure::Offscreen
        );
        assert_eq!(
            matches!(*app.residency(card), Residency::Hibernated),
            current == Exposure::Offscreen
        );
        assert!(!surface.is_unsized_spawn());
        surface.stop_for_test();
    }
}

#[test]
fn exact_issued_live_descriptor_wins_over_missing_saved_directory() {
    let (_, _, mut source) = fixture();
    source.launch.working_directory = PathBuf::from("/absent/saved-terminal-fixture");
    if let TerminalContinuity::RelaunchAvailable { recipe, .. } = &mut source.continuity {
        *recipe = source.launch.clone();
    }
    let live = exact_live(&source);
    assert_eq!(
        attachment(&source, &[descriptor(live.clone())], &proof()).unwrap(),
        Some(live)
    );
    assert!(source.continuity.live_proof().is_none());
    assert!(!terminal_ended(&source));
}

#[test]
fn matching_id_cannot_replace_source_recipe_or_resume_evidence() {
    let (_, _, source) = fixture();
    for changed in [false, true] {
        let mut live = exact_live(&source);
        if changed {
            live.resume_hint = Some("different-source".into());
        } else {
            live.launch.working_directory = PathBuf::from("/different-source");
        }
        assert!(attachment(&source, &[descriptor(live)], &proof()).is_err());
    }
    let mut live = exact_live(&source);
    if let TerminalContinuity::DetachedSameBoot {
        host_incarnation, ..
    } = &mut live.continuity
    {
        *host_incarnation = crate::model::HostIncarnation::new("wrong-host");
    }
    assert!(attachment(&source, &[descriptor(live)], &proof()).is_err());
}

#[test]
fn proofless_source_does_not_guess_a_descendant_or_assume_incomplete_host_absence() {
    let (_, _, source) = fixture();
    let mut successor = exact_live(&source);
    successor.id = TerminalId::new();
    successor.recovery_origin = Some(source.id);
    assert!(attachment(&source, &[descriptor(successor)], &proof()).is_err());
    let mut incomplete = proof();
    incomplete.boot_id = crate::model::BootId::new("");
    assert!(attachment(&source, &[], &incomplete).is_err());
    assert_eq!(attachment(&source, &[], &proof()).unwrap(), None);
}

#[test]
fn shared_creation_and_existing_worker_are_not_saved_dormant_candidates() {
    let (mut app, card, source) = fixture();
    Arc::make_mut(&mut app.durable)
        .pending_terminal_creations
        .insert(card);
    assert!(!app.prepare_saved_terminal(card, &source));
    Arc::make_mut(&mut app.durable)
        .pending_terminal_creations
        .remove(&card);
    app.shared_views.attached.insert(card);
    assert!(!app.prepare_saved_terminal(card, &source));
    app.shared_views.attached.remove(&card);
    app.begin_terminal_start(card);
    assert!(!app.prepare_saved_terminal(card, &source));
    drop(app.finish_terminal_start(card));
}

#[test]
fn pending_then_exact_absence_keeps_the_original_descriptor_and_clears_start_status() {
    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    assert!(!app.saved_terminal_ready(card));
    assert_eq!(
        app.saved_terminal_status(card),
        Some(("Checking saved terminal", true))
    );
    assert!(app.saved_terminal_view(card).is_some());
    drop(app.update_saved_terminal(complete(card, source.clone(), request, Ok(None))));
    assert!(app.saved_terminal_ready(card));
    assert_eq!(app.saved_terminal_status(card), None);
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Terminal(source.clone())
    );
    assert!(!terminal_ended(&source));
    assert!(!app.terminal_start_in_flight(card));
}

#[test]
fn saved_terminal_relaunch_waits_but_reconnect_can_inspect_while_reopening() {
    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    drop(app.update_saved_terminal(complete(card, source.clone(), request, Ok(None))));
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));

    let held = app.update_saved_terminal(Action::User {
        card,
        request,
        command: Command::Relaunch,
    });
    assert_eq!(held.units(), 0);
    assert_eq!(app.saved_terminal_current(card).unwrap().request, request);
    assert!(app.saved_terminal_ready(card));
    assert!(app.saved_terminals.outstanding.is_empty());
    assert!(app.saved_terminals.queue.is_empty());
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Terminal(source)
    );

    let inspect = app.update_saved_terminal(Action::User {
        card,
        request,
        command: Command::Reconnect,
    });
    assert!(inspect.units() > 0);
    assert!(app.terminal_start_in_flight(card));
}

#[test]
fn a_late_absent_relaunch_inspection_keeps_its_saved_reader_while_reopening() {
    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    drop(app.update_saved_terminal(complete(card, source.clone(), request, Ok(None))));
    drop(app.update_saved_terminal(Action::User {
        card,
        request,
        command: Command::Relaunch,
    }));
    assert!(app.terminal_start_in_flight(card));
    let request = app.saved_terminal_current(card).unwrap().request;
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    let mut reply = complete(card, source.clone(), request, Ok(None));
    let Action::Inspected { relaunch, .. } = &mut reply else {
        unreachable!();
    };
    *relaunch = true;
    drop(app.update_saved_terminal(reply));

    assert_eq!(app.saved_terminal_current(card).unwrap().request, request);
    assert!(app.saved_terminal_view(card).is_some());
    assert!(app.saved_terminal_ready(card));
    assert!(!app.terminal_start_in_flight(card));
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Terminal(source)
    );
    assert_eq!(
        app.status.as_ref().map(|status| status.message.as_str()),
        app.workspace_write_hold_reason()
    );

    app.set_workspace_reopening(None);
    assert!(!app.terminal_start_in_flight(card));
    let inspect = app.update_saved_terminal(Action::User {
        card,
        request,
        command: Command::Relaunch,
    });
    assert!(inspect.units() > 0);
    assert!(app.terminal_start_in_flight(card));
}

#[test]
fn reconnect_keeps_saved_terminal_controls_in_place_while_checking() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    use iced_accessibility::accesskit::{Rect, Role};

    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let bounds = |app: &Cagents, card, width| -> HashMap<String, Rect> {
        let mut view = app.saved_terminal_view(card).unwrap();
        let mut tree = Tree::new(view.as_widget());
        let node = view.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 900.0)),
        );
        let accessible =
            view.as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        accessible
            .root()
            .iter()
            .chain(accessible.children())
            .filter_map(|entry| {
                let node = entry.node();
                (node.role() == Role::Button)
                    .then(|| (node.label().unwrap().to_owned(), node.bounds().unwrap()))
            })
            .collect()
    };
    for width in [500.0, 1400.0] {
        for absent in [true, false] {
            let (mut app, card, source) = fixture();
            let request = pending(&mut app, card, &source);
            drop(app.update_saved_terminal(complete(
                card,
                source,
                request,
                if absent {
                    Ok(None)
                } else {
                    Err("inventory unavailable".into())
                },
            )));
            let idle = bounds(&app, card, width);
            assert_eq!(
                idle.contains_key("Explicitly relaunch the saved terminal"),
                absent
            );
            drop(app.inspect_saved_terminal(card));
            assert!(
                !app.saved_terminal_ready(card),
                "relaunch stays fenced while checking"
            );
            assert_eq!(
                bounds(&app, card, width),
                idle,
                "controls moved at {width}px, absent={absent}"
            );
        }
    }
}

#[test]
fn inventory_failure_is_actionable_and_never_dormant_ready() {
    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    drop(app.update_saved_terminal(complete(
        card,
        source,
        request,
        Err("startup custody unresolved".into()),
    )));
    assert!(!app.saved_terminal_ready(card));
    assert_eq!(
        app.saved_terminal_status(card),
        Some(("Couldn't reconnect. Open it to try again.", false))
    );
    assert!(app.saved_terminal_view(card).is_some());
    assert!(!app.terminal_start_in_flight(card));
}

/// An install whose terminal is gone, or can't be asked about, isn't running:
/// its agent can be installed again until its tab is tried again.
#[test]
fn a_disconnected_install_does_not_count_as_running() {
    use crate::account::install;
    use crate::agent::Provider;

    for absent in [true, false] {
        let (mut app, card, mut source) = fixture();
        source.launch = install::recipe(
            Provider::Claude,
            crate::model::LaunchRecipe::shell("/fixture".into()).unwrap(),
        );
        app.card_state_mut(card).unwrap().kind = CardKind::Terminal(source.clone());
        let request = pending(&mut app, card, &source);
        drop(app.sync_installs());
        assert!(app.account_ui.installing(Provider::Claude));

        drop(app.update_saved_terminal(complete(
            card,
            source,
            request,
            if absent {
                Ok(None)
            } else {
                Err("inventory unavailable".into())
            },
        )));
        drop(app.sync_installs());
        assert!(
            !app.account_ui.installing(Provider::Claude),
            "absent={absent}"
        );
        assert!(!app.account_ui.looking_for_test());

        drop(app.inspect_saved_terminal(card));
        drop(app.sync_installs());
        assert!(app.account_ui.installing(Provider::Claude));
    }
}

/// A daemon that answers again is asked about the saved terminals it left
/// unchecked, and not about one it already said it doesn't have.
#[test]
fn a_daemon_that_answers_again_is_asked_about_its_unchecked_saved_terminals() {
    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    drop(app.update_saved_terminal(complete(
        card,
        source.clone(),
        request,
        Err("the daemon did not answer".into()),
    )));
    assert!(app.saved_terminal_unavailable(card));
    app.saved_terminals
        .entries
        .get_mut(&card)
        .unwrap()
        .authority = crate::agent_execution::Authority::default();
    drop(app.recheck_unavailable_saved_terminals());
    let entry = app.saved_terminal_current(card).unwrap();
    assert!(matches!(entry.disposition, Disposition::Pending));
    assert_ne!(entry.request, request);

    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    drop(app.update_saved_terminal(complete(card, source, request, Ok(None))));
    drop(app.recheck_unavailable_saved_terminals());
    let entry = app.saved_terminal_current(card).unwrap();
    assert!(matches!(entry.disposition, Disposition::Dormant));
}

#[test]
fn stale_and_duplicate_callbacks_cannot_install_dormancy_or_consume_a_new_worker() {
    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    let mut replacement = source.clone();
    replacement.resume_hint = Some("new saved source".into());
    app.card_state_mut(card).unwrap().kind = CardKind::Terminal(replacement.clone());
    let stale = complete(card, source, request, Ok(None));
    drop(app.update_saved_terminal(stale.clone()));
    assert!(app.saved_terminal_current(card).is_none());
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Terminal(replacement)
    );
    app.begin_terminal_start(card);
    drop(app.update_saved_terminal(stale));
    assert!(
        app.terminal_start_in_flight(card),
        "duplicate must not spend a newer start"
    );
    drop(app.finish_terminal_start(card));
}

#[test]
fn saved_user_intents_are_blocked_by_modals_and_update_but_results_can_settle() {
    let (_, card, source) = fixture();
    let request = uuid::Uuid::new_v4();
    for command in [
        Command::Reconnect,
        Command::Relaunch,
        Command::CopyDetails,
        Command::Folder,
        Command::NewTerminal,
        Command::Close,
    ] {
        let message = Message::SavedTerminal(Action::User {
            card,
            request,
            command,
        });
        assert!(user_workspace_message_blocked_while_modal(&message));
        assert!(user_message_blocked_during_update(&message));
    }
    let result = Message::SavedTerminal(complete(card, source, request, Ok(None)));
    assert!(!user_workspace_message_blocked_while_modal(&result));
    assert!(!user_message_blocked_during_update(&result));
}

#[test]
fn a_replaced_presentation_cannot_launch_from_a_queued_old_button() {
    let (mut app, card, source) = fixture();
    assert!(app.prepare_saved_terminal(card, &source));
    let request = app.saved_terminals.entries[&card].request;
    app.saved_terminals.entries.get_mut(&card).unwrap().request = uuid::Uuid::new_v4();
    for command in [
        Command::Reconnect,
        Command::Relaunch,
        Command::Folder,
        Command::NewTerminal,
        Command::Close,
    ] {
        drop(app.update_saved_terminal(Action::User {
            card,
            request,
            command,
        }));
        assert!(!app.terminal_start_in_flight(card));
        assert!(app.card_state(card).unwrap().existence.is_open());
    }
}

#[test]
fn old_proof_saved_panes_use_the_same_non_spawning_admission_marker() {
    let (mut app, card, source) = fixture();
    let source = exact_live(&source);
    app.card_state_mut(card).unwrap().kind = CardKind::Terminal(source.clone());
    assert!(app.prepare_saved_terminal(card, &source));
    let entry = app.saved_terminal_current(card).unwrap();
    assert_eq!(entry.source, source);
    assert!(!app.saved_terminal_ready(card));
    assert!(!matches!(
        app.cards.get(&card),
        Some(CardRuntime::Terminal(_))
    ));
}

#[test]
fn a_window_of_saved_panes_has_one_active_inspection_lane() {
    let (mut app, first, source) = fixture();
    let original_card = app.card_state(first).unwrap().clone();
    let mut cards = vec![(first, source)];
    for _ in 0..5 {
        let mut card = original_card.clone();
        card.id = CardId::new();
        let CardKind::Terminal(source) = &mut card.kind else {
            unreachable!()
        };
        source.id = TerminalId::new();
        cards.push((card.id, source.clone()));
        Arc::make_mut(&mut app.durable).cards.push(card);
    }
    for (card, source) in &cards {
        assert!(app.prepare_saved_terminal(*card, source));
        let entry = app.saved_terminals.entries.get_mut(card).unwrap();
        entry.authority = crate::agent_execution::Authority::default();
        entry.socket = Ok(Some(
            crate::terminal::ipc::daemon_socket_path().expect("fixture socket address"),
        ));
        // This is a task-construction test; no task is polled and no socket,
        // filesystem probe, daemon or provider is opened.
        drop(app.inspect_saved_terminal(*card));
    }
    assert_eq!(app.terminal_starts_in_flight(), 1);
    assert_eq!(app.saved_terminals.outstanding.len(), 1);
    assert_eq!(app.saved_terminals.queue.len(), cards.len() - 1);
    let (card, source) = cards[0].clone();
    let request = app.saved_terminals.entries[&card].request;
    drop(app.update_saved_terminal(complete(card, source, request, Ok(None))));
    assert!(app.saved_terminal_ready(card));
    assert_eq!(
        app.terminal_starts_in_flight(),
        1,
        "only the next queued inspection is admitted"
    );
    assert_eq!(app.saved_terminals.outstanding.len(), 1);
    assert_eq!(app.saved_terminals.queue.len(), cards.len() - 2);
}

#[test]
fn directory_evidence_is_presentation_and_does_not_change_the_saved_recipe() {
    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    // Submit the actual same owned completion with explicit missing-folder data.
    let action = Action::Inspected {
        card,
        source: Box::new(source.clone()),
        request,
        socket: Some(crate::terminal::ipc::daemon_socket_path().expect("fixture socket address")),
        relaunch: false,
        directory: Directory::Missing,
        result: Ok(None),
    };
    drop(app.update_saved_terminal(action));
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Terminal(source)
    );
    assert!(app.saved_terminal_ready(card));
    assert!(app.saved_terminal_view(card).is_some());
}

#[test]
fn diagnostics_cannot_borrow_user_scope_or_a_later_endpoint() {
    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    assert!(!app.saved_terminal_diagnostics_allowed(card));
    drop(app.update_saved_terminal(complete(card, source, request, Ok(None))));
    assert!(app.saved_terminal_diagnostics_allowed(card));
    let endpoint = app.saved_terminals.entries[&card].socket.clone();
    app.saved_terminals
        .entries
        .get_mut(&card)
        .unwrap()
        .authority =
        crate::agent_execution::Authority::session("synthetic-scoped-capability".into());
    assert!(!app.saved_terminal_diagnostics_allowed(card));
    let entry = app.saved_terminals.entries.get_mut(&card).unwrap();
    entry.authority = crate::agent_execution::Authority::default();
    entry.socket = Ok(Some(PathBuf::from(
        "/different-selected-endpoint/control.sock",
    )));
    assert!(!app.saved_terminal_diagnostics_allowed(card));
    app.saved_terminals.entries.get_mut(&card).unwrap().socket = endpoint;
    app.begin_terminal_start(card);
    assert!(!app.saved_terminal_diagnostics_allowed(card));
    drop(app.finish_terminal_start(card));
}

#[test]
fn a_missing_or_unverified_directory_has_no_enabled_relaunch_callback() {
    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    drop(app.update_saved_terminal(complete(card, source.clone(), request, Ok(None))));
    for directory in [Directory::Missing, Directory::Unknown] {
        app.saved_terminals
            .entries
            .get_mut(&card)
            .unwrap()
            .directory = directory;
        drop(app.update_saved_terminal(Action::User {
            card,
            request,
            command: Command::Relaunch,
        }));
        assert!(
            !app.terminal_start_in_flight(card),
            "even an old queued callback must not start inspection or relaunch"
        );
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Terminal(source.clone())
        );
        assert!(app.saved_terminal_view(card).is_some());
    }
}

#[test]
fn a_saved_agent_offers_what_its_relaunch_will_start() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    use iced_accessibility::accesskit::Role;

    const CONVERSATION: &str = "a1b2c3d4-1111-4111-8111-123456789abc";
    const RELAUNCH: &str = "Explicitly relaunch the saved terminal";
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    // Every accessible label in the view, and the relaunch button's state.
    let rendered = |app: &Cagents, card| {
        let mut view = app.saved_terminal_view(card).unwrap();
        let mut tree = Tree::new(view.as_widget());
        let node = view.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(1400.0, 900.0)),
        );
        let accessible =
            view.as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let nodes: Vec<_> = accessible
            .root()
            .iter()
            .chain(accessible.children())
            .map(|entry| entry.node().clone())
            .collect();
        let relaunch = nodes
            .iter()
            .find(|node| node.role() == Role::Button && node.label() == Some(RELAUNCH))
            .map(|node| (!node.is_disabled(), node.description().map(str::to_owned)))
            .expect("an absent terminal offers relaunch");
        let labels: Vec<String> = nodes
            .iter()
            .filter_map(|node| node.label().or(node.value()).map(str::to_owned))
            .collect();
        (relaunch, labels)
    };
    for (arguments, hint, label, refused) in [
        // The saved command names the conversation exactly.
        (vec!["--resume", CONVERSATION], None, "Resume chat", false),
        // Observation lost track of it, as after `/clear`: the picker.
        (
            vec!["--resume", CONVERSATION],
            Some(2),
            "Choose chat",
            false,
        ),
        // The same, with an option the picker won't replay: nothing safe.
        (
            vec!["--resume", CONVERSATION, "--unknown-option"],
            Some(2),
            "Restart",
            true,
        ),
        // Observation confirmed the named conversation: the saved command.
        (
            vec!["--resume", CONVERSATION, "--unknown-option"],
            Some(3),
            "Restart",
            false,
        ),
    ] {
        let (mut app, card, mut source) = fixture();
        source.launch.program = "claude".into();
        source.launch.arguments = arguments.iter().map(|&argument| argument.into()).collect();
        source.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: source.launch.clone(),
            last_exit: None,
        };
        source.resume_hint = hint.map(|version| {
            serde_json::json!({"version": version, "recipe": source.launch}).to_string()
        });
        app.card_state_mut(card).unwrap().kind = CardKind::Terminal(source.clone());
        let request = pending(&mut app, card, &source);
        drop(app.update_saved_terminal(complete(card, source.clone(), request, Ok(None))));

        let ((enabled, description), labels) = rendered(&app, card);
        assert!(
            labels.iter().any(|shown| shown == label),
            "{arguments:?} v{hint:?} shows {label}: {labels:?}"
        );
        assert_eq!(enabled, !refused, "{arguments:?} v{hint:?}");
        assert_eq!(
            description.is_some(),
            refused,
            "only a refused relaunch says why: {description:?}"
        );
        assert_eq!(
            labels
                .iter()
                .any(|shown| shown.contains("cagents can't restart this agent")),
            refused,
            "{arguments:?} v{hint:?}"
        );

        // A relaunch queued before the view disabled it starts nothing.
        drop(app.update_saved_terminal(Action::User {
            card,
            request,
            command: Command::Relaunch,
        }));
        assert_eq!(
            app.terminal_start_in_flight(card),
            !refused,
            "{arguments:?} v{hint:?}"
        );
        if refused {
            assert!(app.saved_terminal_view(card).is_some());
        }
    }
}

#[test]
fn a_device_says_its_saved_directory_is_missing_only_in_its_own_refusal() {
    use crate::control::ControlError;
    use crate::device_service::Reply;
    let refused = |message: &str| {
        Err(ControlError::Remote {
            code: crate::terminal::ipc::ProtocolErrorCode::InvalidRequest,
            message: message.into(),
            retryable: false,
        })
    };
    assert!(matches!(
        device_directory(Ok(Reply::Directory {
            path: "/device/repo".into(),
            entries: Vec::new(),
        })),
        Directory::Available
    ));
    assert!(matches!(
        device_directory(refused(
            "directory has more than 4096 entries; open a narrower path"
        )),
        Directory::Available
    ));
    assert!(matches!(
        device_directory(refused("directory contains a non-UTF-8 name")),
        Directory::Available
    ));
    assert!(matches!(
        device_directory(refused("No such file or directory (os error 2)")),
        Directory::Missing
    ));
    assert!(matches!(
        device_directory(refused("Not a directory (os error 20)")),
        Directory::Missing
    ));
    assert!(matches!(
        device_directory(refused("Permission denied (os error 13)")),
        Directory::Unknown
    ));
    // This computer failing to reach the device says nothing of its files.
    assert!(matches!(
        device_directory(Err(ControlError::Connect(std::io::Error::from(
            std::io::ErrorKind::NotFound
        )))),
        Directory::Unknown
    ));
    assert!(matches!(
        device_directory(Err(ControlError::ConnectionClosed)),
        Directory::Unknown
    ));
}

#[test]
fn a_device_window_checks_its_saved_terminals_through_the_bridge_that_never_starts_a_daemon() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_SAVED_TERMINAL";
    const TEST: &str = "app::saved_terminal::tests::a_device_window_checks_its_saved_terminals_through_the_bridge_that_never_starts_a_daemon";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_RUNTIME_DIR", &runtime)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }

    crate::device::save(crate::device::Device {
        name: "saved-term".into(),
        host: "fixture-device".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("saved-term")).unwrap();
    assert!(crate::device::is_remote());

    let (mut app, card, source) = fixture();
    assert!(
        app.prepare_saved_terminal(card, &source),
        "a device window's saved terminal waits on its own card"
    );
    let bridge = crate::terminal::existing_daemon_socket_path().unwrap();
    let entry = app.saved_terminals.entries.get(&card).unwrap();
    assert_eq!(entry.socket.as_ref().unwrap().as_ref(), Some(&bridge));
    assert!(
        crate::terminal::ipc::local_daemon_socket_path()
            .ok()
            .as_ref()
            != Some(&bridge),
        "never this computer's daemon"
    );
    // New work goes through the bridge that may start the device's daemon,
    // which the card never uses, yet the card still counts as current.
    let starting = crate::terminal::ipc::daemon_socket_path().unwrap();
    assert_ne!(starting, bridge);
    assert!(app.saved_terminal_current(card).is_some());
    // A check taken again takes the bridge as it is then.
    app.saved_terminals.entries.get_mut(&card).unwrap().socket =
        Ok(Some("/stale/daemon.sock".into()));
    drop(app.inspect_saved_terminal(card));
    let entry = app.saved_terminals.entries.get(&card).unwrap();
    assert_eq!(entry.socket.as_ref().unwrap().as_ref(), Some(&bridge));
}

#[test]
fn a_card_says_when_its_device_is_too_old_to_look_for_the_terminal() {
    let (mut app, card, source) = fixture();
    for (error, outdated) in [
        (terminal_launch::RECOVERY_NEEDS_UPDATE, true),
        ("the device did not answer", false),
    ] {
        let request = pending(&mut app, card, &source);
        drop(app.update(Message::SavedTerminal(complete(
            card,
            source.clone(),
            request,
            Err(error.into()),
        ))));
        let entry = app.saved_terminal_current(card).unwrap();
        assert!(matches!(entry.disposition, Disposition::Unavailable));
        assert_eq!(entry.device_outdated, outdated);
        assert!(app.saved_terminal_view(card).is_some());
    }
}

#[test]
fn retained_startup_blocks_absence_but_keeps_exact_live_attachments_inspectable() {
    let (_, _, source) = fixture();
    let live = exact_live(&source);
    let result = inspect_inventory(&source, &[descriptor(live.clone())], &proof(), || {
        panic!("an exact available attachment must not request general startup readiness")
    });
    assert_eq!(result.unwrap(), Some(live));
    assert!(
        inspect_inventory(&source, &[], &proof(), || Err(
            "retained startup ownership".into()
        ))
        .is_err()
    );
    let mut conflicting = exact_live(&source);
    conflicting.launch.working_directory = PathBuf::from("/different-source");
    assert!(
        inspect_inventory(&source, &[descriptor(conflicting)], &proof(), || {
            panic!("a source conflict cannot be converted into admitted absence")
        })
        .is_err()
    );
}

#[test]
fn an_issued_unknown_exit_is_saved_ready_only_after_fresh_post_gate_confirmation() {
    let (_, _, source) = fixture();
    let before = source.clone();
    let result = inspect_inventory(&source, &[descriptor(source.clone())], &proof(), || {
        Ok(vec![descriptor(source.clone())])
    })
    .unwrap();
    assert!(
        result.is_none(),
        "saved readiness never mounts the completed surface"
    );
    assert_eq!(source, before);
    assert!(!terminal_ended(&source), "no exit record was manufactured");
    assert!(surface_attachment_allowed(&source).is_err());
    assert!(
        inspect_inventory(&source, &[descriptor(source.clone())], &proof(), || {
            Err("retained startup ownership".into())
        })
        .is_err()
    );
    assert!(
        inspect_inventory(&source, &[descriptor(source.clone())], &proof(), || {
            Ok(vec![])
        })
        .is_err(),
        "the exact completed record must still exist after readiness"
    );
}

#[test]
fn scoped_saved_controls_cannot_dispatch_user_commands_but_user_recovery_remains_available() {
    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    drop(app.update_saved_terminal(complete(card, source.clone(), request, Ok(None))));
    app.saved_terminals
        .entries
        .get_mut(&card)
        .unwrap()
        .authority =
        crate::agent_execution::Authority::session("synthetic-scoped-capability".into());
    let original = app.durable.cards.clone();
    for command in [
        Command::Reconnect,
        Command::Relaunch,
        Command::Folder,
        Command::NewTerminal,
        Command::Close,
    ] {
        assert!(!allows_command(
            &app.saved_terminals.entries[&card].authority,
            command
        ));
        let task = app.update_saved_terminal(Action::User {
            card,
            request,
            command,
        });
        assert!(
            iced::runtime::task::into_stream(task).is_none(),
            "refused controls cannot enqueue a picker, bridge, launch, close or inspection"
        );
        assert_eq!(app.durable.cards, original);
        assert!(!app.terminal_start_in_flight(card));
    }
    assert!(allows_command(
        &app.saved_terminals.entries[&card].authority,
        Command::CopyDetails
    ));
    app.saved_terminals
        .entries
        .get_mut(&card)
        .unwrap()
        .authority = crate::agent_execution::Authority::default();
    for command in [
        Command::Reconnect,
        Command::Relaunch,
        Command::Folder,
        Command::NewTerminal,
        Command::Close,
    ] {
        assert!(allows_command(
            &app.saved_terminals.entries[&card].authority,
            command
        ));
    }
    // Construct, but never poll, the ordinary User reinspection task.
    let task = app.update_saved_terminal(Action::User {
        card,
        request,
        command: Command::Relaunch,
    });
    assert!(iced::runtime::task::into_stream(task).is_some());
    assert!(app.terminal_start_in_flight(card));
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Terminal(source)
    );
}

#[test]
fn same_host_completed_source_uses_exact_inventory_before_replay_recovery() {
    let (_, _, source) = fixture();
    let saved = exact_live(&source);
    let mut completed = source.clone();
    completed.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: completed.launch.clone(),
        last_exit: Some(crate::model::TerminalExit {
            code: Some(7),
            signal: None,
            occurred_at_unix_ms: 123,
        }),
    };
    let selected = current_host_attachment(&saved, &[descriptor(completed.clone())], &proof())
        .unwrap()
        .unwrap();
    assert_eq!(selected, completed);
    assert!(surface_attachment_allowed(&selected).is_ok());
    assert_eq!(
        saved,
        exact_live(&source),
        "the saved descriptor is unchanged"
    );
    let unknown = current_host_attachment(&saved, &[descriptor(source.clone())], &proof())
        .unwrap()
        .unwrap();
    assert_eq!(unknown, source);
    assert!(surface_attachment_allowed(&unknown).is_err());
    let live = current_host_attachment(&saved, &[descriptor(saved.clone())], &proof())
        .unwrap()
        .unwrap();
    assert!(surface_attachment_allowed(&live).is_ok());
}

#[test]
fn direct_inventory_cannot_bypass_changed_host_lineage_or_replace_source_evidence() {
    let (_, _, source) = fixture();
    let saved = exact_live(&source);
    let mut changed = proof();
    changed.host_incarnation = crate::model::HostIncarnation::new("replacement-host");
    assert_eq!(
        current_host_attachment(&saved, &[descriptor(source.clone())], &changed).unwrap(),
        None
    );
    assert_eq!(
        current_host_attachment(&saved, &[], &proof()).unwrap(),
        None
    );
    let mut wrong = source;
    wrong.launch.working_directory = PathBuf::from("/wrong-recipe");
    assert!(current_host_attachment(&saved, &[descriptor(wrong)], &proof()).is_err());
}

/// An agent's conversation can change while no window is open to hear of it.
#[test]
fn a_running_terminal_is_attached_with_the_conversation_it_moved_on_to() {
    let (_, _, source) = fixture();
    let saved = exact_live(&source);
    let mut hosted = saved.clone();
    hosted.resume_hint = Some("a-later-conversation".into());
    hosted.transcript_path = Some(PathBuf::from("/later/transcript.jsonl"));
    assert_ne!(hosted, saved);
    let listed = [descriptor(hosted.clone())];
    assert_eq!(
        current_host_attachment(&saved, &listed, &proof()).unwrap(),
        Some(hosted.clone())
    );
    assert_eq!(
        terminal_launch::initial_terminal_attachment(&saved, &listed, &proof()).unwrap(),
        Some(hosted)
    );
    // Without that daemon's proof the ID alone doesn't show it is the same.
    assert!(attachment(&source, &listed, &proof()).is_err());
}

#[test]
fn transcript_context_is_bound_to_the_saved_nonce_source_and_selected_endpoint() {
    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    drop(app.update_saved_terminal(complete(card, source.clone(), request, Ok(None))));
    let context = app.saved_terminal_transcript_context(card).unwrap();
    assert_eq!(context.0, request);
    assert_eq!(
        Some(context.1.clone()),
        crate::terminal::ipc::daemon_socket_path().ok()
    );
    app.saved_terminals.entries.get_mut(&card).unwrap().socket =
        Ok(Some(PathBuf::from("/different-selected-service")));
    assert!(app.saved_terminal_transcript_context(card).is_none());
    app.saved_terminals.entries.get_mut(&card).unwrap().socket = Ok(Some(context.1));
    let replacement = uuid::Uuid::new_v4();
    app.saved_terminals.entries.get_mut(&card).unwrap().request = replacement;
    assert_eq!(
        app.saved_terminal_transcript_context(card).unwrap().0,
        replacement
    );
    if let CardKind::Terminal(current) = &mut Arc::make_mut(&mut app.durable).cards[0].kind {
        current.resume_hint = Some("new-source".into());
    }
    assert!(app.saved_terminal_transcript_context(card).is_none());
}

#[test]
fn post_gate_inventory_cannot_hide_an_owner_published_during_startup() {
    let (_, _, source) = fixture();
    let live = exact_live(&source);
    assert!(
        inspect_inventory(&source, &[], &proof(), || {
            Ok(vec![descriptor(live.clone())])
        })
        .is_err(),
        "pre-gate absence cannot override newly published live ownership"
    );
    assert_eq!(
        inspect_inventory(&source, &[], &proof(), || Ok(vec![])).unwrap(),
        None
    );
    let saved = exact_live(&source);
    let mut descendant = live;
    descendant.id = TerminalId::new();
    descendant.recovery_origin = Some(source.id);
    assert!(
        confirm_disconnected(&saved, None, &[descriptor(descendant)], &proof()).is_err(),
        "an unused replay plan cannot hide a newly published descendant"
    );
}

#[test]
fn confirmed_completed_saved_state_refuses_changed_source_lineage_or_incomplete_proof() {
    let (_, _, source) = fixture();
    let mut changed = source.clone();
    changed.resume_hint = Some("changed-after-readiness".into());
    assert!(
        confirm_disconnected(&source, Some(&source), &[descriptor(changed)], &proof()).is_err()
    );
    let mut descendant = exact_live(&source);
    descendant.id = TerminalId::new();
    descendant.recovery_origin = Some(source.id);
    assert!(
        confirm_disconnected(
            &source,
            Some(&source),
            &[descriptor(source.clone()), descriptor(descendant)],
            &proof()
        )
        .is_err()
    );
    let mut incomplete = proof();
    incomplete.boot_id = crate::model::BootId::new("");
    assert!(confirm_disconnected(&source, None, &[], &incomplete).is_err());
}

#[test]
fn startup_qualification_keeps_saved_readiness_separate_from_unresolved_and_live_owners() {
    let (mut app, card, source) = fixture();
    let request = pending(&mut app, card, &source);
    drop(app.update_saved_terminal(complete(card, source.clone(), request, Ok(None))));
    assert!(app.saved_terminal_ready(card));
    assert_eq!(app.startup_pane_check(), Ok(true));
    for _ in 0..3 {
        drop(app.qualify_startup_terminals());
        assert!(app.terminal_adoption.restored_agent_attaches.is_empty());
        assert_eq!(app.terminal_starts_in_flight(), 0);
    }

    let mut unresolved = app.durable.cards[0].clone();
    unresolved.id = CardId::new();
    let mut unresolved_source = source.clone();
    unresolved_source.id = TerminalId::new();
    unresolved.kind = CardKind::Terminal(unresolved_source.clone());
    let mut live = unresolved.clone();
    live.id = CardId::new();
    let mut live_source = exact_live(&source);
    live_source.id = TerminalId::new();
    live.kind = CardKind::Terminal(live_source.clone());
    Arc::make_mut(&mut app.durable)
        .cards
        .extend([unresolved.clone(), live.clone()]);
    app.cards.insert(unresolved.id, CardRuntime::Loading);
    app.cards.insert(live.id, CardRuntime::Loading);
    assert!(app.prepare_saved_terminal(unresolved.id, &unresolved_source));
    app.lifecycle.register(
        live.id,
        Exposure::Offscreen,
        Residency::Hibernated,
        Instant::now(),
    );
    assert_eq!(
        app.startup_pane_check(),
        Ok(false),
        "unresolved saved inspection and unattached live owner remain pending"
    );
    drop(app.qualify_startup_terminals());
    assert!(
        app.terminal_start_in_flight(live.id),
        "known-live ownership still uses the actual serial attach path"
    );
    assert!(!app.terminal_start_in_flight(card));
    assert!(!app.terminal_start_in_flight(unresolved.id));
    assert!(
        app.terminal_adoption.restored_agent_attaches.is_empty(),
        "saved entries never enter the legacy attachment queue"
    );
    assert_eq!(app.startup_pane_check(), Ok(false));

    // Leave just the unresolved saved pane beside the verified one. Settling a
    // different live owner's serial bookkeeping must not waive this pending check.
    Arc::make_mut(&mut app.durable)
        .cards
        .retain(|state| state.id != live.id);
    app.cards.remove(&live.id);
    app.lifecycle.remove(live.id);
    drop(app.finish_terminal_start(live.id));
    assert_eq!(app.startup_pane_check(), Ok(false));
    for _ in 0..3 {
        drop(app.qualify_startup_terminals());
        assert!(app.terminal_adoption.restored_agent_attaches.is_empty());
        assert_eq!(app.terminal_starts_in_flight(), 0);
    }
    Arc::make_mut(&mut app.durable)
        .cards
        .retain(|state| state.id != unresolved.id);
    app.cards.remove(&unresolved.id);
    assert_eq!(
        app.startup_pane_check(),
        Ok(true),
        "a window containing only verified saved data is ready"
    );
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Terminal(source)
    );
}

/// A saved check that raced an owner being published is not a verdict on the
/// terminal. A waiting startup gate checks it again the way Reconnect does,
/// and the next check can settle it.
#[test]
fn a_startup_gate_checks_a_raced_saved_terminal_again() {
    let (mut app, card, source) = fixture();
    app.startup_gate = crate::app::startup_gate::State::fixture_opened();
    let request = pending(&mut app, card, &source);
    drop(app.update_saved_terminal(complete(
        card,
        source,
        request,
        Err("The terminal changed while cagents was checking it. Reconnect again".into()),
    )));
    assert_eq!(
        app.saved_terminal_status(card),
        Some(("Couldn't reconnect. Open it to try again.", false))
    );
    assert_eq!(
        app.startup_pane_check(),
        Ok(false),
        "a race is not a final refusal"
    );
    drop(app.qualify_startup_terminals());
    assert!(!app.terminal_start_in_flight(card), "paced, not spun");
    app.startup_gate.retries.expire_delay();
    drop(app.qualify_startup_terminals());
    complete_inspection(&mut app, card, Ok(None));
    assert!(app.saved_terminal_ready(card));
    assert_eq!(app.startup_pane_check(), Ok(true));
}

/// A refusal that stays the same across checks is reported once its window
/// has passed, with its reason.
#[test]
fn a_startup_gate_reports_a_saved_terminal_that_keeps_refusing() {
    const REFUSAL: &str = "The existing terminal has different saved source evidence";
    let (mut app, card, source) = fixture();
    app.startup_gate = crate::app::startup_gate::State::fixture_opened();
    let request = pending(&mut app, card, &source);
    drop(app.update_saved_terminal(complete(card, source, request, Err(REFUSAL.into()))));
    assert_eq!(app.startup_pane_check(), Ok(false));
    app.startup_gate.retries.expire_delay();
    drop(app.qualify_startup_terminals());
    complete_inspection(&mut app, card, Err(REFUSAL.into()));
    assert_eq!(
        app.startup_pane_check(),
        Ok(false),
        "not reported within seconds of the first refusal"
    );
    app.startup_gate.retries.expire_window();
    let report = app.startup_pane_check().unwrap_err();
    assert!(report.contains(REFUSAL), "{report}");
    drop(app.qualify_startup_terminals());
    assert!(!app.terminal_start_in_flight(card), "reported, not retried");
}

/// A close that is asked for while the pane waits to be checked, and then
/// cancelled, leaves a pane that can still be reconnected.
#[test]
fn a_saved_pane_kept_open_after_its_check_was_skipped_can_reconnect() {
    let (mut app, first, source) = fixture();
    let mut second = app.card_state(first).unwrap().clone();
    second.id = CardId::new();
    let kept = second.id;
    let CardKind::Terminal(kept_source) = &mut second.kind else {
        unreachable!()
    };
    kept_source.id = TerminalId::new();
    let kept_source = kept_source.clone();
    Arc::make_mut(&mut app.durable).cards.push(second);
    for (card, source) in [(first, &source), (kept, &kept_source)] {
        assert!(app.prepare_saved_terminal(card, source));
        let entry = app.saved_terminals.entries.get_mut(&card).unwrap();
        entry.authority = crate::agent_execution::Authority::default();
        entry.socket = Ok(Some(
            crate::terminal::ipc::daemon_socket_path().expect("fixture socket address"),
        ));
        drop(app.inspect_saved_terminal(card));
    }
    assert_eq!(app.saved_terminals.queue.len(), 1);

    app.queue_card_close(kept, true);
    assert!(app.pane_close_owned(kept));
    let request = app.saved_terminals.entries[&first].request;
    drop(app.update_saved_terminal(complete(first, source, request, Ok(None))));
    assert!(app.saved_terminals.queue.is_empty());
    assert!(!app.terminal_start_in_flight(kept));

    app.stop_waiting_to_close(kept);
    assert!(!app.pane_close_owned(kept));
    assert!(app.saved_terminal_unavailable(kept));
    let request = app.saved_terminals.entries[&kept].request;
    drop(app.update_saved_terminal(Action::User {
        card: kept,
        request,
        command: Command::Reconnect,
    }));
    assert!(app.terminal_start_in_flight(kept));
}

/// A saved pane waiting its turn behind a removal that never finishes shows
/// Close as pressable, and its own Close does what the waiting notice
/// promises: pressed again, the pane stops waiting and closes now.
#[test]
fn a_saved_pane_waiting_its_turn_closes_from_its_own_close() {
    let (mut app, card, source) = fixture();
    assert!(app.prepare_saved_terminal(card, &source));
    let entry = app.saved_terminals.entries.get_mut(&card).unwrap();
    entry.authority = crate::agent_execution::Authority::default();
    let request = entry.request;
    drop(app.update(Message::Sidebar(crate::app::SidebarAction::OpenSettings)));
    let settings = app.utility_card(&CardKind::Settings).unwrap();
    app.workspace.request_close(settings).unwrap();
    drop(app.update(Message::CloseCard(card)));
    assert!(app.close_waiting_its_turn(card));
    assert!(app.close_control_enabled(card));

    drop(app.update_saved_terminal(Action::User {
        card,
        request,
        command: Command::Close,
    }));
    assert!(app.terminal_close_state.queued.is_empty());
    assert_eq!(
        app.workspace
            .pending_close()
            .map(|pending| pending.unmounting),
        Some(card)
    );
}
