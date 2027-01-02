use super::super::notification_ui::{Action as NotificationAction, card_session};
use super::*;
use crate::{
    agent::Provider,
    agent_execution::{Run, State as RunState},
    automation_ui::test_support::automation,
    automations::{Firing, FiringState, Request, Response, RunDetail},
    model::{AgentId, BootId, HostIncarnation, HostSessionId, RunId},
    notifications::{Event, Evidence, Kind, Notice, Snapshot, Target as NoticeTarget},
};
use uuid::Uuid;

fn host(incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("automation-test-host"),
        boot_id: BootId::new("automation-test-boot"),
        host_incarnation: HostIncarnation::new(incarnation),
    }
}

fn receipt() -> RunDetail {
    let automation = automation();
    let name = automation.definition.name.clone();
    let run = Run {
        id: RunId::new(),
        agent: AgentId::new(),
        state: RunState::Running,
        revision: 2,
        accepted_ms: 1,
        started_ms: Some(2),
        finished_ms: None,
        provider_key: Some("provider-turn".into()),
        result: Default::default(),
    };
    RunDetail {
        chat_detached: false,
        prompt: None,
        definition: automation.definition,
        firing: Firing {
            id: Uuid::new_v4(),
            automation: automation.id,
            name,
            revision: automation.execution_revision,
            trigger: crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            state: FiringState::Running,
            release_pending: false,
            cancel_requested: false,
            created_ms: 1,
            started_ms: run.started_ms,
            finished_ms: None,
            agent: Some(run.agent),
            run: Some(run.id),
            skip: None,
            diagnostic: None,
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            command: None,
            agreed_command: None,
            trigger_source: None,
            trigger_id: None,
        },
        agent: None,
        run: Some(run),
    }
}

fn run_notice(detail: &mut RunDetail, revision: u64, kind: Kind) -> Notice {
    let run = detail.run.as_mut().unwrap();
    run.revision = revision;
    let (run_state, firing_state) = match kind {
        Kind::Waiting => (RunState::Waiting, FiringState::Waiting),
        Kind::Succeeded => (RunState::Succeeded, FiringState::Succeeded),
        _ => unreachable!("test models waiting and completion edges"),
    };
    run.state = run_state;
    run.finished_ms = run_state.is_terminal().then_some(revision);
    detail.firing.state = firing_state;
    detail.firing.finished_ms = run.finished_ms;
    Notice {
        id: Uuid::new_v4(),
        event: Event {
            target: NoticeTarget::AgentRun(run.id),
            source_session: None,
            provider: Some(Provider::Claude),
            directory: Some(detail.definition.agent.target.directory.clone()),
            destination: None,
            evidence: Evidence {
                key: if kind == Kind::Waiting {
                    format!("{}:waiting:{revision}", run.id)
                } else {
                    run.id.to_string()
                },
                kind,
            },
            content: None,
        },
        delivered: true,
        acknowledged: false,
        window: None,
    }
}

fn open_automations() -> Cagents {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.workspace.resize_viewport(1_500.0);
    drop(app.open_utility_card(CardKind::Automations));
    app.refresh_ui.focused = true;
    app
}

/// A form reads the models of the account its bot would run on as it opens,
/// without a chat having been opened, and offers them once they arrive.
#[test]
fn an_open_form_reads_and_takes_the_models_it_offers() {
    let mut app = open_automations();
    let directory = tempfile::tempdir().unwrap();
    app.account_ui.cache = Some(crate::account::cache::Cache::at(directory.path()));
    app.account_ui.models_reading.clear();
    drop(app.update(Message::AutomationUi(Action::New)));
    assert!(app.automation_ui.has_draft());
    let reading = app.account_ui.models_reading.clone();
    let account = reading.first().expect("its models are read").clone();
    let provider = app.known_account(&account).unwrap().provider;
    let listed = |app: &Cagents| app.automation_ui.models_for_test().of(provider, None).len();
    assert_eq!(listed(&app), 0);

    let catalog = crate::account::cache::CatalogObservation {
        probed: true,
        ..crate::account::cache::Catalog {
            models: vec![crate::chat::Model {
                id: "new".into(),
                label: "New".into(),
                reasoning: Vec::new(),
            }],
            observed_at: crate::chat::now_ms().unwrap(),
            default_model: None,
            reasoning_defaults: Default::default(),
        }
        .into()
    };
    drop(app.update(Message::AccountUi(
        crate::app::account_ui::Action::ModelsRead(account, provider, Some(catalog)),
    )));
    assert!(app.automation_ui.has_draft());
    assert_eq!(listed(&app), 1);
    // It isn't asked for again with everything else done in the form.
    drop(app.update(Message::AutomationUi(Action::Precheck(true))));
    assert!(app.account_ui.models_reading.is_empty());
}

fn observe(app: &mut Cagents, notice: &Notice) {
    drop(
        app.update_notifications(NotificationAction::Snapshot(Snapshot {
            notices: vec![notice.clone()],
            diagnostic: None,
        })),
    );
}

fn reply(app: &mut Cagents, sequence: u64, detail: RunDetail, host: &HostSessionProof) {
    let card = app.utility_card(&CardKind::Automations).unwrap();
    reply_to(app, sequence, detail, (card, host.clone()));
}

fn reply_to(
    app: &mut Cagents,
    sequence: u64,
    detail: RunDetail,
    receipt_source: (CardId, HostSessionProof),
) {
    drop(app.update(Message::AutomationReceived {
        sequence,
        result: Arc::new(Ok(Response::Detail(Box::new(detail)))),
        receipt_source: Some(receipt_source),
        open_from: None,
    }));
}

#[test]
fn a_history_open_reply_keeps_sidebar_search_focused() {
    use super::super::{tests::AppFrames, workspace_model_sync::tests::mounted_automation_chat};

    let (mut app, model, pane, _) = mounted_automation_chat();
    drop(app.open_utility_card(CardKind::Automations));
    let automation_card = app.utility_card(&CardKind::Automations).unwrap();
    let mut detail = receipt();
    let agent = model.agents[0].clone();
    let crate::agent_execution::Origin::Automation { id } = agent.origin else {
        unreachable!("the fixture has an automation agent");
    };
    detail.firing.automation = id;
    detail.firing.agent = Some(agent.id);
    detail.run.as_mut().unwrap().agent = agent.id;
    detail.agent = Some(agent);
    run_notice(&mut detail, 3, Kind::Succeeded);
    let open = HistoryOpen {
        firing: detail.firing.id,
        card: automation_card,
        generation: app.workspace_view_generation,
    };
    drop(app.update_automation_ui(Action::Run(open.firing)));
    reply(&mut app, 1, detail.clone(), &host("history"));
    let Some(Effect::Request {
        sequence,
        request: Request::ShowFiring { id },
    }) = app.automation_ui.update(Action::OpenSession)
    else {
        panic!("opening the selected run requests its current receipt");
    };
    assert_eq!(id, open.firing);
    assert!(!app.automation_ui.can_open_run());

    let mut frames = AppFrames::new();
    frames.settle(&mut app, open.focus());
    assert_eq!(
        frames.focused,
        Some(crate::automation_ui::open_run_agent_id(open.firing))
    );
    let search = app.update(Message::FocusProjectSearch);
    frames.settle(&mut app, search);
    assert_eq!(frames.focused, Some(sidebar::search_focus_id()));

    frames.settle(
        &mut app,
        automation_reply(
            sequence,
            Ok(Response::Detail(Box::new(detail))),
            None,
            Some(open),
        ),
    );
    assert!(app.automation_ui.can_open_run());
    assert!(app.card_state(pane.id).is_some());
    assert_eq!(app.workspace.focused(), Some(automation_card));
    assert_eq!(frames.focused, Some(sidebar::search_focus_id()));
}

#[test]
fn opening_receipt_only_acknowledges_evidence_it_covers() {
    for newer_kind in [Kind::Waiting, Kind::Succeeded] {
        let mut app = open_automations();
        let host = host("receipt-host");
        drop(app.update_notifications(NotificationAction::HostBound(host.clone().into())));
        let mut older = receipt();
        run_notice(&mut older, 3, Kind::Waiting);
        let mut newer = older.clone();
        let notice = run_notice(&mut newer, 5, newer_kind);
        let firing = older.firing.id;

        drop(app.update_automation_ui(Action::Run(firing)));
        // The broker watcher overtakes the initial, older detail reply.
        observe(&mut app, &notice);
        reply(&mut app, 1, older, &host);
        assert!(!app.notification_ui.acknowledged_for_test(notice.id));

        drop(app.update_automation_ui(Action::Run(firing)));
        reply(&mut app, 2, newer, &host);
        assert!(app.notification_ui.acknowledged_for_test(notice.id));
    }
}

#[test]
fn automatic_and_manual_receipt_refreshes_preserve_unread_attention() {
    for refresh in [Action::Tick, Action::Refresh] {
        let mut app = open_automations();
        let host = host("receipt-host");
        drop(app.update_notifications(NotificationAction::HostBound(host.clone().into())));
        let mut detail = receipt();
        drop(app.update_automation_ui(Action::Run(detail.firing.id)));
        reply(&mut app, 1, detail.clone(), &host);

        drop(app.update_automation_ui(refresh));
        let notice = run_notice(&mut detail, 3, Kind::Waiting);
        observe(&mut app, &notice);
        reply(&mut app, 2, detail, &host);
        assert!(!app.notification_ui.acknowledged_for_test(notice.id));

        // A later snapshot cannot mistake the refreshed revision for a read.
        observe(&mut app, &notice);
        assert!(!app.notification_ui.acknowledged_for_test(notice.id));
    }
}

#[test]
fn notice_activation_acknowledges_late_evidence_from_the_receipt_host() {
    for kind in [Kind::Waiting, Kind::Succeeded] {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.workspace.resize_viewport(1_500.0);
        app.refresh_ui.focused = true;
        let card = app.workspace.focused().unwrap();
        let session = card_session(app.card_state(card).unwrap()).unwrap();
        let receipt_host = host("receipt-host");
        let mut detail = receipt();
        let mut notice = run_notice(&mut detail, 3, kind);

        drop(app.update_notifications(NotificationAction::Activated(notice.event.target())));
        for _ in 0..60 {
            app.workspace.tick(Duration::from_millis(16));
        }
        assert!(
            app.workspace
                .is_in_viewport(app.utility_card(&CardKind::Automations).unwrap())
        );
        reply(&mut app, 1, detail, &receipt_host);
        assert!(!app.notification_ui.acknowledged_for_test(notice.id));

        // Leaving that receipt and reading another cannot undo the first read.
        drop(app.update_automation_ui(Action::CloseRun));
        let other = receipt();
        drop(app.update_automation_ui(Action::Run(other.firing.id)));
        reply(&mut app, 2, other, &receipt_host);

        drop(app.update_notifications(NotificationAction::HostBound(host("other-host").into())));
        observe(&mut app, &notice);
        assert!(!app.notification_ui.acknowledged_for_test(notice.id));

        drop(app.update_notifications(NotificationAction::HostBound(receipt_host.into())));
        notice.event.source_session = Some(session);
        observe(&mut app, &notice);
        assert!(app.notification_ui.acknowledged_for_test(notice.id));
        assert!(!app.sidebar_state.has_card_update(card));
    }
}

#[test]
fn receipt_with_a_lagging_status_preserves_the_outcome_notice() {
    let mut app = open_automations();
    let host = host("receipt-host");
    drop(app.update_notifications(NotificationAction::HostBound(host.clone().into())));
    let mut detail = receipt();
    let notice = run_notice(&mut detail, 3, Kind::Succeeded);
    detail.firing.state = FiringState::Running;
    drop(app.update_automation_ui(Action::Run(detail.firing.id)));
    observe(&mut app, &notice);
    reply(&mut app, 1, detail, &host);
    assert!(!app.notification_ui.acknowledged_for_test(notice.id));
}

#[test]
fn an_explicit_receipt_waits_for_pane_focus_and_an_uncovered_window() {
    let mut app = open_automations();
    let automation_card = app.workspace.focused().unwrap();
    let host = host("receipt-host");
    drop(app.update_notifications(NotificationAction::HostBound(host.clone().into())));
    let mut detail = receipt();
    let notice = run_notice(&mut detail, 3, Kind::Waiting);
    observe(&mut app, &notice);
    drop(app.update_automation_ui(Action::Run(detail.firing.id)));

    drop(app.open_utility_card(CardKind::Work));
    assert_ne!(app.workspace.focused(), Some(automation_card));
    reply(&mut app, 1, detail, &host);
    assert!(!app.notification_ui.acknowledged_for_test(notice.id));

    let main = window::Id::RESERVED;
    app.core.set_main_window_id(Some(main));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, false))));
    drop(app.update(Message::FocusCard(automation_card)));
    assert!(!app.notification_ui.acknowledged_for_test(notice.id));

    app.device_ui.open = true;
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, true))));
    assert!(!app.notification_ui.acknowledged_for_test(notice.id));

    drop(app.update(Message::Device(device_ui::Action::Close)));
    assert!(app.notification_ui.acknowledged_for_test(notice.id));
}

#[test]
fn an_explicit_receipt_waits_for_the_focused_pane_to_enter_the_viewport() {
    let mut app = open_automations();
    app.workspace.resize_viewport(500.0);
    let automation_card = app.workspace.focused().unwrap();
    drop(app.open_utility_card(CardKind::Work));
    drop(app.open_utility_card(CardKind::Settings));
    drop(app.update(Message::FocusCard(automation_card)));
    for _ in 0..60 {
        app.workspace.tick(Duration::from_millis(16));
    }

    let scroll = |app: &mut Cagents, offset| {
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Scrolled(workspace_widget::ViewportSample {
                offset,
                width: 500.0,
                user_input: true,
            }),
        }));
    };
    scroll(&mut app, 0.0);
    assert!(app.workspace.is_in_viewport(automation_card));
    let host = host("receipt-host");
    drop(app.update_notifications(NotificationAction::HostBound(host.clone().into())));
    let mut detail = receipt();
    let notice = run_notice(&mut detail, 3, Kind::Waiting);
    observe(&mut app, &notice);
    drop(app.update_automation_ui(Action::Run(detail.firing.id)));

    let last = app.workspace.geometry().cards().last().unwrap().start;
    scroll(&mut app, last);
    assert_eq!(app.workspace.focused(), Some(automation_card));
    assert!(!app.workspace.is_in_viewport(automation_card));
    reply(&mut app, 1, detail, &host);
    assert!(!app.notification_ui.acknowledged_for_test(notice.id));

    scroll(&mut app, 0.0);
    assert_eq!(app.workspace.focused(), Some(automation_card));
    assert!(app.workspace.is_in_viewport(automation_card));
    assert!(app.notification_ui.acknowledged_for_test(notice.id));
}

#[test]
fn replacing_a_hidden_receipt_discards_its_unseen_read_without_acking_new_evidence() {
    let mut app = open_automations();
    let host = host("receipt-host");
    drop(app.update_notifications(NotificationAction::HostBound(host.clone().into())));
    let mut detail = receipt();
    let first = run_notice(&mut detail, 3, Kind::Waiting);
    let mut refreshed = detail.clone();
    let newer = run_notice(&mut refreshed, 5, Kind::Succeeded);
    drop(
        app.update_notifications(NotificationAction::Snapshot(Snapshot {
            notices: vec![first.clone(), newer.clone()],
            diagnostic: None,
        })),
    );

    drop(app.update_automation_ui(Action::Run(detail.firing.id)));
    app.device_ui.open = true;
    reply(&mut app, 1, detail, &host);
    drop(app.update_automation_ui(Action::Refresh));
    reply(&mut app, 2, refreshed, &host);
    drop(app.update(Message::Device(device_ui::Action::Close)));

    assert!(!app.notification_ui.acknowledged_for_test(first.id));
    assert!(!app.notification_ui.acknowledged_for_test(newer.id));
}

#[test]
fn a_delayed_receipt_cannot_mark_attention_read_in_a_replacement_pane() {
    let mut app = open_automations();
    let original = app.workspace.focused().unwrap();
    let host = host("receipt-host");
    drop(app.update_notifications(NotificationAction::HostBound(host.clone().into())));
    let mut detail = receipt();
    let notice = run_notice(&mut detail, 3, Kind::Waiting);
    observe(&mut app, &notice);
    drop(app.update_automation_ui(Action::Run(detail.firing.id)));

    drop(app.open_utility_card(CardKind::Work));
    drop(app.update(Message::CloseCard(original)));
    drop(app.update(Message::CommitClose(original)));
    assert!(app.utility_card(&CardKind::Automations).is_none());
    drop(app.open_utility_card(CardKind::Automations));
    assert_ne!(app.workspace.focused(), Some(original));
    reply_to(&mut app, 1, detail, (original, host));

    assert!(!app.notification_ui.acknowledged_for_test(notice.id));
}

fn listed(app: &mut Cagents, sequence: u64, result: Result<Response, String>) {
    drop(app.update(Message::AutomationReceived {
        sequence,
        result: Arc::new(result),
        receipt_source: None,
        open_from: None,
    }));
}

/// A run can go to an account added since the window read them. It is named as
/// soon as it is read, and by its new name once that changes.
#[test]
fn a_run_on_an_account_added_elsewhere_is_named_once_it_is_read() {
    use crate::{
        account::Account,
        automations::{AccountReason, RunAccount},
    };
    let mut app = open_automations();
    let home = tempfile::tempdir().unwrap();
    let key = Uuid::new_v4();
    let work = Account::linked(Provider::Codex, key, home.path().to_path_buf());
    let mut detail = receipt();
    detail.firing.account = Some(RunAccount {
        account: work.id(),
        reason: AccountReason::Default,
        instead_of: None,
        billed: None,
        unlisted: None,
    });
    drop(app.update_automation_ui(Action::Run(detail.firing.id)));
    reply(&mut app, 1, detail, &host("accounts"));
    let name = |app: &Cagents| app.automation_ui.account_name(&work.id());
    assert_eq!(name(&app), "another Codex account");

    app.choose_accounts_for_test(|registry| {
        registry
            .link(
                Provider::Codex,
                key,
                home.path().to_path_buf(),
                None,
                None,
                1,
            )
            .unwrap();
        registry.set_label(&work, Some("Work".into()));
    });
    // Any update ends with the names as they are; this one is a late reply.
    listed(&mut app, 0, Err("late".into()));
    assert_eq!(name(&app), "Work");
    app.choose_accounts_for_test(|registry| registry.set_label(&work, Some("Office".into())));
    listed(&mut app, 0, Err("late".into()));
    assert_eq!(name(&app), "Office");
}

/// Answers every read the pane makes, one after another, until it wants none.
fn read_all(app: &mut Cagents) {
    for _ in 0..8 {
        if app.automation_subscription().units() != 0 {
            drop(app.update_automation_ui(Action::Tick));
        }
        let Some((sequence, nothing)) =
            crate::automation_ui::test_support::nothing(&app.automation_ui)
        else {
            return;
        };
        listed(app, sequence, Ok(nothing));
    }
    panic!("the pane goes on reading what hasn't changed");
}

/// The pane reads again when the daemon says automations changed, once the
/// read in flight is done, and not otherwise: nothing polls it.
#[test]
fn a_visible_pane_reads_what_changed_and_nothing_else() {
    let mut app = open_automations();
    drop(app.update_automation_ui(Action::Refresh));
    read_all(&mut app);
    assert_eq!(app.automation_subscription().units(), 0, "nothing changed");

    drop(app.update_notifications(NotificationAction::AutomationsChanged));
    assert_ne!(app.automation_subscription().units(), 0);
    drop(app.update_automation_ui(Action::Tick));
    assert_eq!(app.automation_subscription().units(), 0, "reading");

    // A change while that read is in flight is read once it is done.
    drop(app.update_notifications(NotificationAction::AutomationsChanged));
    assert_eq!(app.automation_subscription().units(), 0);
    let (sequence, nothing) =
        crate::automation_ui::test_support::nothing(&app.automation_ui).unwrap();
    listed(&mut app, sequence, Ok(nothing));
    assert_ne!(app.automation_subscription().units(), 0);
    read_all(&mut app);
    assert_eq!(app.automation_subscription().units(), 0);

    // A read that fails is tried again, later each time.
    drop(app.update_notifications(NotificationAction::AutomationsChanged));
    drop(app.update_automation_ui(Action::Tick));
    let sequence = app.automation_ui.in_flight_for_test().unwrap();
    listed(&mut app, sequence, Err("The daemon is busy".into()));
    assert_eq!(app.automation_ui.read_failures(), 1);
    assert_ne!(app.automation_subscription().units(), 0);
    assert!(automation_retry(1) < automation_retry(3));
    assert_eq!(automation_retry(40), Duration::from_secs(60));
    // Losing the watch says nothing about the daemon, so the retry still
    // waits; the daemon telling the window of a change is read at once.
    drop(app.update_notifications(NotificationAction::AutomationsUnwatched));
    assert_eq!(app.automation_ui.read_failures(), 1);
    drop(app.update_notifications(NotificationAction::AutomationsChanged));
    assert_eq!(app.automation_ui.read_failures(), 0);
    read_all(&mut app);
    assert_eq!(app.automation_ui.read_failures(), 0);
    assert_eq!(app.automation_subscription().units(), 0);
}

/// A pane under a dialog reads nothing when automations change, and reads
/// what changed once the dialog closes.
#[test]
fn a_covered_pane_reads_what_changed_when_it_shows() {
    let mut app = open_automations();
    drop(app.update_automation_ui(Action::Refresh));
    read_all(&mut app);
    app.device_ui.open = true;
    drop(app.update_notifications(NotificationAction::AutomationsChanged));
    assert_eq!(app.automation_subscription().units(), 0, "covered");
    app.device_ui.open = false;
    assert_ne!(app.automation_subscription().units(), 0);
}

#[test]
fn an_occluded_window_pauses_automations_reads_until_visible_again() {
    let mut app = open_automations();
    let main = window::Id::RESERVED;
    app.core.set_main_window_id(Some(main));
    drop(app.update_automation_ui(Action::Refresh));
    read_all(&mut app);
    drop(app.update_notifications(NotificationAction::AutomationsChanged));

    // Unfocused but unoccluded still reads owed automation changes.
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, false))));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Occluded(
        main, false,
    ))));
    assert_ne!(app.automation_subscription().units(), 0);

    // Occluded pauses automation reads.
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Occluded(main, true))));
    assert_eq!(app.automation_subscription().units(), 0, "occluded");

    // Visible again resumes reading owed automation changes.
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Occluded(
        main, false,
    ))));
    assert_ne!(app.automation_subscription().units(), 0);
}

/// The list is read before the pane first opens, for the sidebar, which goes
/// on showing it while the pane reads the runs it opens on.
#[test]
fn the_list_read_ahead_stays_while_the_pane_opens() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.workspace.resize_viewport(1_500.0);
    app.refresh_ui.focused = true;
    app.automation_ui.changed();
    assert_eq!(app.automation_subscription().units(), 0, "no daemon yet");
    drop(app.update_notifications(NotificationAction::HostBound(host("ahead").into())));
    drop(app.update_notifications(NotificationAction::AutomationsChanged));
    assert_ne!(app.automation_subscription().units(), 0);
    drop(app.update_automation_ui(Action::Tick));
    assert_eq!(app.automation_subscription().units(), 0, "reading");
    listed(
        &mut app,
        1,
        Ok(Response::Listed(vec![automation().summary(None)])),
    );

    // With the sidebar Bots section always shown while the window is unoccluded,
    // daemon changes refresh the sidebar even when no bots are pinned and the
    // Automations pane is closed.
    drop(app.update_notifications(NotificationAction::AutomationsChanged));
    assert_ne!(app.automation_subscription().units(), 0);

    drop(app.open_automations());
    assert!(app.automation_ui.list_loaded());
    assert_eq!(app.automation_ui.summaries().len(), 1);
    assert!(app.automation_ui.in_flight_for_test().is_some());
    read_all(&mut app);
    assert!(app.automation_ui.has_read());

    // Opened once more, it shows what it read and reads that again behind it.
    drop(app.open_automations());
    assert!(app.automation_ui.has_read());
    assert!(app.automation_ui.read_owed(), "nothing in flight holds it");
}

/// A draft offers each project's directories but one being removed, each with
/// the accounts that work started there by itself would use.
#[test]
fn draft_targets_are_the_directories_work_can_start_in() {
    use crate::sidebar::RowDeletion;
    let project = |name: &str, worktrees: &[&str]| {
        SidebarProject::new(
            crate::model::ProjectId::new(),
            crate::repository::RepositoryId::new(),
            name.into(),
            worktrees[0].into(),
            worktrees
                .iter()
                .map(|path| {
                    SidebarWorktree::new(
                        crate::model::WorktreeId::new(),
                        path.into(),
                        None,
                        false,
                        false,
                        None,
                        None,
                        None,
                    )
                })
                .collect(),
            Vec::new(),
        )
    };
    let mut app = open_automations();
    let mut own = project("own", &["/own", "/worktrees/own", "/worktrees/leaving"]);
    own.worktrees[2].deletion = Some(RowDeletion::Deleting);
    let mut folder = project("folder", &["/folder"]);
    folder.kind = crate::model::ProjectKind::Folder;
    *app.sidebar_model.projects = vec![own, folder];
    let home = tempfile::tempdir().unwrap();
    let linked = app.account_ui.link_project_default_fixture(
        Provider::Codex,
        Path::new("/own"),
        home.path(),
    );

    drop(app.update_automation_ui(Action::Tick));
    assert!(
        app.automation_ui.targets_for_test().is_empty(),
        "only a draft needs them"
    );
    drop(app.update_automation_ui(Action::New));
    let targets = app.automation_ui.targets_for_test();
    let directories: Vec<_> = targets
        .iter()
        .map(|target| target.target.directory.to_str().unwrap())
        .collect();
    assert_eq!(directories, ["/own", "/worktrees/own", "/folder"]);
    let names: Vec<_> = targets
        .iter()
        .map(|target| (target.project.as_str(), target.label.as_str()))
        .collect();
    assert_eq!(
        names,
        [
            ("own", "Main checkout"),
            ("own", "own"),
            ("folder", "Main checkout")
        ]
    );
    assert_eq!(targets[1].defaults[&Provider::Codex], linked);
    assert_ne!(targets[2].defaults[&Provider::Codex], linked);
}

/// The pane's own next read joins the one made ahead for it, once, and
/// nothing else it asks for is answered by that.
#[test]
fn a_read_ahead_is_joined_once_and_dropped_when_overtaken() {
    let mut app = open_automations();
    listed(
        &mut app,
        1,
        Ok(Response::Listed(vec![automation().summary(None)])),
    );
    let id = automation().id;
    let history = Request::History {
        id: Some(id),
        before: None,
        limit: 50,
    };
    drop(app.update_automation_ui(Action::Select(id)));
    assert!(app.automation_reads_ahead.take(&history).is_some());
    assert!(app.automation_reads_ahead.take(&history).is_none());

    // A run opened from its notice overtakes the automation being read.
    let mut app = open_automations();
    listed(
        &mut app,
        1,
        Ok(Response::Listed(vec![automation().summary(None)])),
    );
    drop(app.update_automation_ui(Action::Select(id)));
    drop(app.update_automation_ui(Action::InspectRun(RunId::new())));
    assert!(app.automation_reads_ahead.take(&history).is_none());
}

fn open_dirty_draft_prompt(
    app: &mut Cagents,
    frames: &mut super::super::tests::AppFrames,
    trigger: Action,
) -> u64 {
    let start = app.update(Message::AutomationUi(Action::New));
    frames.settle(app, start);
    assert_eq!(
        frames.focused,
        Some(crate::automation_ui::draft_editor_focus_id())
    );
    let edit = app.update(Message::AutomationUi(Action::Field(
        crate::automation_ui::Field::Name,
        "Unsaved automation".into(),
    )));
    frames.settle(app, edit);
    assert!(app.automation_ui.draft_dirty());
    let prompt = app.update(Message::AutomationUi(trigger));
    frames.settle(app, prompt);
    assert!(app.automation_ui.draft_dialog_open());
    assert_eq!(
        frames.focused,
        Some(crate::automation_ui::draft_dialog_focus_id())
    );
    let Some(Action::KeepDraft(generation)) = app.automation_ui.keep_draft_action() else {
        panic!("discard prompt must be open");
    };
    generation
}

/// Discarding an automation draft closes the modal and restores keyboard focus
/// whether the deferred action finishes locally or issues a daemon request.
#[test]
fn discarding_automation_draft_restores_keyboard_focus() {
    use super::super::tests::AppFrames;
    use iced::futures::{FutureExt, StreamExt};

    // Closing the draft returns None from automation_ui.update.
    let mut app = open_automations();
    let card = app.workspace.focused().unwrap();
    let expected = app.card_keyboard_focus(card);
    let mut frames = AppFrames::new();
    let generation = open_dirty_draft_prompt(&mut app, &mut frames, Action::CancelEdit);

    let discard = app.update(Message::AutomationUi(Action::DiscardDraft(generation)));
    assert!(!app.automation_ui.draft_dialog_open());
    assert!(!app.automation_ui.has_draft());
    frames.settle(&mut app, discard);
    assert_eq!(frames.focused, Some(expected));

    // Switching to another automation returns Some(Effect::Request).
    let mut app = open_automations();
    let card = app.workspace.focused().unwrap();
    let expected = app.card_keyboard_focus(card);
    let mut frames = AppFrames::new();
    let generation = open_dirty_draft_prompt(&mut app, &mut frames, Action::Select(Uuid::new_v4()));

    let discard = app.update(Message::AutomationUi(Action::DiscardDraft(generation)));
    assert!(!app.automation_ui.draft_dialog_open());
    assert!(!app.automation_ui.has_draft());
    let first = iced::runtime::task::into_stream(discard)
        .expect("discarding while switching automations must restore keyboard focus")
        .next()
        .now_or_never();
    let Some(Some(iced::runtime::Action::Widget(focus))) = first else {
        panic!("keyboard focus restoration must run before the follow-up request");
    };
    let focus = iced::advanced::widget::operate(focus).map(|()| unreachable!());
    frames.settle(&mut app, focus);
    assert_eq!(frames.focused, Some(expected));
}

/// Resume and Run now in a bot's inspector open Automations and, over unsaved
/// changes there, the question of discarding them. No scroll reaches the panes
/// beneath that, so Automations has to come into view after it, with what was
/// asked of the bot on it, or with the changes that are kept.
#[test]
fn a_pane_opened_with_a_dialog_is_in_view_once_that_closes() {
    use super::super::tests::AppFrames;
    use std::sync::Mutex;

    struct Offset(widget::Id, Arc<Mutex<Option<f32>>>);
    impl iced::advanced::widget::Operation for Offset {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            _: iced::Rectangle,
            _: iced::Rectangle,
            translation: iced::Vector,
            _: &mut dyn iced::advanced::widget::operation::Scrollable,
        ) {
            if id == Some(&self.0) {
                *self.1.lock().unwrap() = Some(translation.x);
            }
        }
    }
    let offset = |app: &mut Cagents, frames: &mut AppFrames| {
        let found = Arc::new(Mutex::new(None));
        let read = Offset(app.workspace_scroll_id.clone(), Arc::clone(&found));
        frames.settle(
            app,
            iced::advanced::widget::operate(read).map(|()| unreachable!()),
        );
        let found = found.lock().unwrap().take();
        found.expect("the strip is shown")
    };

    // None of the scrolls to `card` is carried out, as under a dialog.
    let go_to = |app: &mut Cagents, card: CardId| {
        drop(app.update(Message::FocusCard(card)));
        let start = std::time::Instant::now();
        for frame in 0..100 {
            let at = start + std::time::Duration::from_millis(16 * frame);
            drop(app.update(Message::Frame(at)));
        }
    };

    let answers: [(fn(u64) -> Action, bool); 2] =
        [(Action::DiscardDraft, false), (Action::KeepDraft, true)];
    for (answer, keeps_draft) in answers {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.workspace.resize_viewport(1_300.0);
        app.settings.default_column_fraction = 1.0;
        let beside = app.workspace.focused().unwrap();
        drop(app.open_utility_card(CardKind::Automations));
        let automations = app.workspace.focused().unwrap();
        go_to(&mut app, beside);
        let mut frames = AppFrames::new();
        assert_eq!(offset(&mut app, &mut frames), 0.0);
        go_to(&mut app, automations);
        assert!(app.workspace.camera().offset() > 0.0);
        assert_eq!(offset(&mut app, &mut frames), 0.0);

        let generation = open_dirty_draft_prompt(&mut app, &mut frames, Action::CancelEdit);
        let closed = app.update(Message::AutomationUi(answer(generation)));
        assert!(!app.modal_is_open());
        assert_eq!(app.automation_ui.has_draft(), keeps_draft);
        frames.settle(&mut app, closed);
        assert!(
            offset(&mut app, &mut frames) > 0.0,
            "in view, with the draft kept: {keeps_draft}"
        );
    }
}

/// When another modal sits beneath the draft discard prompt, keeping or
/// replacing the draft restores focus onto that remaining modal rather than
/// moving focus to the editor behind it.
#[test]
fn closing_automation_draft_prompt_focuses_covered_modal_instead_of_editor() {
    use super::super::tests::AppFrames;

    // KeepDraft with Resume open underneath.
    let mut app = open_automations();
    let mut frames = AppFrames::new();
    let generation = open_dirty_draft_prompt(&mut app, &mut frames, Action::CancelEdit);
    app.resume_ui.open = true;
    assert_eq!(app.top_modal(), Some(ModalLayer::AutomationDraft));

    let keep = app.update(Message::AutomationUi(Action::KeepDraft(generation)));
    assert!(!app.automation_ui.draft_dialog_open());
    assert!(app.automation_ui.has_draft());
    assert_eq!(app.top_modal(), Some(ModalLayer::Resume));
    frames.settle(&mut app, keep);
    assert_eq!(frames.focused, Some(resume_ui::focus_id()));
    assert_ne!(
        frames.focused,
        Some(crate::automation_ui::draft_editor_focus_id())
    );

    // Escape (dismiss_top_modal) with Device open underneath.
    let mut app = open_automations();
    let mut frames = AppFrames::new();
    let _ = open_dirty_draft_prompt(&mut app, &mut frames, Action::CancelEdit);
    app.device_ui.open = true;
    assert_eq!(app.top_modal(), Some(ModalLayer::AutomationDraft));

    let dismissed = app.dismiss_top_modal();
    assert!(!app.automation_ui.draft_dialog_open());
    assert!(app.automation_ui.has_draft());
    assert_eq!(app.top_modal(), Some(ModalLayer::Device));
    frames.settle(&mut app, dismissed);
    assert_eq!(frames.focused, Some(app.device_dialog_focus()));
    assert_ne!(
        frames.focused,
        Some(crate::automation_ui::draft_editor_focus_id())
    );

    // DiscardDraft followed by New (has_draft() stays true) with Resume open underneath.
    let mut app = open_automations();
    let mut frames = AppFrames::new();
    let generation = open_dirty_draft_prompt(&mut app, &mut frames, Action::New);
    app.resume_ui.open = true;
    assert_eq!(app.top_modal(), Some(ModalLayer::AutomationDraft));

    let discard = app.update(Message::AutomationUi(Action::DiscardDraft(generation)));
    assert!(!app.automation_ui.draft_dialog_open());
    assert!(app.automation_ui.has_draft());
    assert_eq!(app.top_modal(), Some(ModalLayer::Resume));
    frames.settle(&mut app, discard);
    assert_eq!(frames.focused, Some(resume_ui::focus_id()));
    assert_ne!(
        frames.focused,
        Some(crate::automation_ui::draft_editor_focus_id())
    );
}

/// With no other modal open, keeping a draft or discarding it into a new draft
/// returns keyboard focus to the draft instructions editor.
#[test]
fn keeping_automation_draft_focuses_editor_when_no_other_modal_is_open() {
    use super::super::tests::AppFrames;

    let mut app = open_automations();
    let mut frames = AppFrames::new();
    let generation = open_dirty_draft_prompt(&mut app, &mut frames, Action::CancelEdit);

    let keep = app.update(Message::AutomationUi(Action::KeepDraft(generation)));
    assert!(!app.automation_ui.draft_dialog_open());
    assert!(app.automation_ui.has_draft());
    assert!(!app.modal_is_open());
    frames.settle(&mut app, keep);
    assert_eq!(
        frames.focused,
        Some(crate::automation_ui::draft_editor_focus_id())
    );

    // Discarding into Action::New also focuses the fresh draft editor.
    let mut app = open_automations();
    let mut frames = AppFrames::new();
    let generation = open_dirty_draft_prompt(&mut app, &mut frames, Action::New);

    let discard = app.update(Message::AutomationUi(Action::DiscardDraft(generation)));
    assert!(!app.automation_ui.draft_dialog_open());
    assert!(app.automation_ui.has_draft());
    assert!(!app.modal_is_open());
    frames.settle(&mut app, discard);
    assert_eq!(
        frames.focused,
        Some(crate::automation_ui::draft_editor_focus_id())
    );
}

/// Pressing Edit on an open automation focuses the draft instructions editor
/// instead of leaving keyboard focus nowhere.
#[test]
fn editing_an_automation_focuses_the_draft_instructions_editor() {
    use super::super::tests::AppFrames;

    let mut app = open_automations();
    let mut frames = AppFrames::new();
    let saved = automation();
    let Some(Effect::Request { sequence, .. }) = app.automation_ui.update(Action::Select(saved.id))
    else {
        panic!("selecting an automation reads its definition");
    };
    listed(
        &mut app,
        sequence,
        Ok(Response::Automation(Box::new(saved))),
    );
    listed(
        &mut app,
        sequence + 1,
        Ok(Response::History(crate::automations::HistoryPage {
            firings: Vec::new(),
            next: None,
        })),
    );
    assert!(!app.automation_ui.has_draft());

    let edit = app.update(Message::AutomationUi(Action::Edit));
    assert!(app.automation_ui.has_draft());
    assert!(!app.modal_is_open());
    frames.settle(&mut app, edit);
    assert_eq!(
        frames.focused,
        Some(crate::automation_ui::draft_editor_focus_id())
    );
}

/// Opening or closing the automation draft discard prompt while covered by a
/// higher-precedence modal leaves keyboard focus untouched inside that
/// covering modal.
#[test]
fn automation_draft_prompt_behind_higher_modal_preserves_covering_focus() {
    use super::super::tests::AppFrames;

    let mut app = open_automations();
    let mut frames = AppFrames::new();
    let start = app.update(Message::AutomationUi(Action::New));
    frames.settle(&mut app, start);
    let edit = app.update(Message::AutomationUi(Action::Field(
        crate::automation_ui::Field::Name,
        "Unsaved automation".into(),
    )));
    frames.settle(&mut app, edit);
    assert!(app.automation_ui.draft_dirty());

    // TransientWorkClose sits above AutomationDraft in ModalLayer::ALL. Keep
    // its close-without-saving view mounted so its non-default button stays
    // present even after the automation draft is discarded.
    app.dialogs.transient_work_close = Some(window::Id::unique());
    app.dialogs.close_save_error = Some("Disk full".into());
    assert_eq!(app.top_modal(), Some(ModalLayer::TransientWorkClose));
    assert_eq!(
        app.nested_modal_focus_target(),
        Some(widget::Id::new(TRANSIENT_CLOSE_CANCEL))
    );

    // Place focus on a non-default control inside TransientWorkClose so any
    // spurious focus_after_dialog() would visibly reset it to Cancel.
    let discard_close = widget::Id::new(TRANSIENT_CLOSE_DISCARD);
    frames.settle(
        &mut app,
        iced::widget::operation::focus(discard_close.clone()).map(cosmic::Action::App),
    );
    assert_eq!(frames.focused, Some(discard_close.clone()));

    // Opening AutomationDraft while covered must not steal or blur focus.
    let opened = app.update_automation_ui(Action::CancelEdit);
    assert!(app.automation_ui.draft_dialog_open());
    assert_eq!(app.top_modal(), Some(ModalLayer::TransientWorkClose));
    frames.settle(&mut app, opened);
    assert_eq!(frames.focused, Some(discard_close.clone()));

    // Closing AutomationDraft via KeepDraft while covered must not reset focus
    // inside TransientWorkClose or move it to the draft editor behind it.
    let Some(Action::KeepDraft(generation)) = app.automation_ui.keep_draft_action() else {
        panic!("discard prompt must be open");
    };
    let kept = app.update(Message::AutomationUi(Action::KeepDraft(generation)));
    assert!(!app.automation_ui.draft_dialog_open());
    assert!(app.automation_ui.has_draft());
    assert_eq!(app.top_modal(), Some(ModalLayer::TransientWorkClose));
    frames.settle(&mut app, kept);
    assert_eq!(frames.focused, Some(discard_close.clone()));

    // Re-opening and closing AutomationDraft via DiscardDraft while covered
    // must likewise leave focus on the same control inside TransientWorkClose.
    let reopened = app.update_automation_ui(Action::CancelEdit);
    assert!(app.automation_ui.draft_dialog_open());
    frames.settle(&mut app, reopened);
    assert_eq!(frames.focused, Some(discard_close.clone()));

    let Some(Action::KeepDraft(generation)) = app.automation_ui.keep_draft_action() else {
        panic!("discard prompt must be open");
    };
    let discarded = app.update(Message::AutomationUi(Action::DiscardDraft(generation)));
    assert!(!app.automation_ui.draft_dialog_open());
    assert!(!app.automation_ui.has_draft());
    assert_eq!(app.top_modal(), Some(ModalLayer::TransientWorkClose));
    frames.settle(&mut app, discarded);
    assert_eq!(frames.focused, Some(discard_close));
}

/// The heading counts a failed bot, so its row has to be marked too.
#[test]
fn a_bot_whose_last_run_failed_says_so_in_its_row() {
    let mut row = automation().summary(Some(FiringState::Succeeded));
    row.enabled = true;
    assert_eq!(super::bot_warning(&row), None);
    let failed = |row: &crate::automations::Summary| {
        let warning = super::bot_warning(row).unwrap();
        assert!(warning.failed);
        warning.reason
    };
    row.last_state = Some(FiringState::Failed);
    assert_eq!(failed(&row), "Last run failed");
    row.failed_because = Some("\nNo such folder\nat line 3".into());
    assert_eq!(failed(&row), "Last run failed: No such folder");
    row.failed_because = Some("a".repeat(300));
    assert!(failed(&row).ends_with("aa…"));
    // A run under way is what the row tells of, before the one that failed.
    row.last_state = Some(FiringState::Running);
    assert_eq!(super::bot_warning(&row), None);
    row.last_state = Some(FiringState::Failed);
    row.enabled = false;
    assert_eq!(super::bot_warning(&row), None, "the person paused it");
    row.paused_because = Some("Its project was closed.".into());
    let paused = super::bot_warning(&row).unwrap();
    assert_eq!(paused.reason, "Its project was closed.");
    assert!(!paused.failed);
}

/// Usage, a slot, the model, the network and the bot's chat come back by
/// themselves.
#[test]
fn a_bot_is_marked_only_for_a_wait_the_person_can_end() {
    use crate::automations::{
        AWAITING_AGENT_SLOT, AWAITING_CAPACITY, AWAITING_CHAT, AWAITING_COMMAND,
        AWAITING_CONNECTION, AWAITING_RETRY, AWAITING_SIGN_IN, AWAITING_USAGE,
    };
    let mut row = automation().summary(Some(FiringState::Accepted));
    row.enabled = true;
    for waiting in [
        AWAITING_USAGE,
        AWAITING_AGENT_SLOT,
        AWAITING_CAPACITY,
        AWAITING_CONNECTION,
        AWAITING_RETRY,
        AWAITING_CHAT,
        AWAITING_COMMAND,
    ] {
        row.waiting = Some(waiting.into());
        assert_eq!(super::bot_warning(&row), None, "{waiting}");
    }
    row.waiting = Some(AWAITING_SIGN_IN.into());
    let warning = super::bot_warning(&row).unwrap();
    assert_eq!(warning.reason, AWAITING_SIGN_IN);
    assert!(!warning.failed);
}

/// Deleting a retained handled bot or moving it to "All projects"
/// (`project_agnostic = true`) drops its kept row from `retained_attention`
/// during `sync_sidebar_bots`, so moving it back (or returning its id) while
/// quiet does not resurrect it as handled under the Attention filter.
#[test]
fn sync_sidebar_bots_prunes_retained_attention_for_deleted_or_project_agnostic_bots() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let project = ProjectId::new();
    let repository = PathBuf::from("/fixture");
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "Fixture".into(),
        repository.clone(),
        Vec::new(),
        Vec::new(),
    ));
    drop(app.update(Message::Sidebar(SidebarAction::SetFilter(
        crate::sidebar::SidebarFilter::Attention,
    ))));

    let list_bots = |app: &mut Cagents, bots: Vec<crate::automations::Summary>| {
        app.automation_ui.make_way();
        let Some(Effect::Request { sequence, .. }) = app.automation_ui.update(Action::ReadList)
        else {
            panic!("reading the bot list must issue a request");
        };
        listed(app, sequence, Ok(Response::Listed(bots)));
    };

    let mut summary = automation().summary(Some(FiringState::Failed));
    summary.enabled = true;
    summary.project_agnostic = false;
    summary.directory = repository.clone();
    summary.repository = Some(repository.clone());
    let row = crate::sidebar::SelectionRow::Bot(summary.id);

    // 1. A project bot that needed attention and becomes quiet stays listed as
    // handled under Attention.
    list_bots(&mut app, vec![summary.clone()]);
    assert!(app.visible_sidebar_rows().contains(&row));

    summary.last_state = Some(FiringState::Succeeded);
    list_bots(&mut app, vec![summary.clone()]);
    assert!(
        app.visible_sidebar_rows().contains(&row),
        "a handled project bot stays listed under Attention"
    );

    // 2. Moving it to "All projects" (`project_agnostic = true`) prunes its
    // retained attention, so moving it back while quiet does not resurrect it.
    summary.project_agnostic = true;
    summary.repository = None;
    list_bots(&mut app, vec![summary.clone()]);
    assert!(!app.visible_sidebar_rows().contains(&row));

    summary.project_agnostic = false;
    summary.repository = Some(repository);
    list_bots(&mut app, vec![summary.clone()]);
    assert!(
        !app.visible_sidebar_rows().contains(&row),
        "returning a quiet bot from All projects must not resurrect it as handled"
    );

    // 3. Deleting a retained handled bot also prunes its retained attention.
    summary.last_state = Some(FiringState::Failed);
    list_bots(&mut app, vec![summary.clone()]);
    assert!(app.visible_sidebar_rows().contains(&row));

    summary.last_state = Some(FiringState::Succeeded);
    list_bots(&mut app, vec![summary.clone()]);
    assert!(app.visible_sidebar_rows().contains(&row));

    list_bots(&mut app, Vec::new());
    assert!(!app.visible_sidebar_rows().contains(&row));

    // If a quiet bot with the same id appears again, it must not be remembered
    // as handled from before deletion.
    list_bots(&mut app, vec![summary]);
    assert!(
        !app.visible_sidebar_rows().contains(&row),
        "deleting a retained handled bot must prune its retained attention"
    );
}

#[test]
fn automation_directory_labels_disambiguate_duplicate_non_main_names() {
    let main = Path::new("/repo");
    let wt_main_name = Path::new("/repo/.worktrees/repo-copy");
    let wt_dup_a = Path::new("/repo/.worktrees/a/feature");
    let wt_dup_b = Path::new("/repo/.worktrees/b/feature");
    let wt_unique = Path::new("/repo/.worktrees/fix");
    let directories = [
        (main, "repo"),
        (wt_main_name, "repo"),
        (wt_dup_a, "feature"),
        (wt_dup_b, "feature"),
        (wt_unique, "fix"),
    ];
    let counts = super::count_non_main_directory_names(&directories, main);
    let labels: Vec<String> = directories
        .iter()
        .map(|(dir, name)| super::automation_directory_label(dir, name, main, &counts))
        .collect();
    assert_eq!(
        labels,
        vec![
            "Main checkout".to_owned(),
            // Main checkout uses "Main checkout", so its raw name stays free.
            "repo".to_owned(),
            format!("feature ({})", display_path(wt_dup_a)),
            format!("feature ({})", display_path(wt_dup_b)),
            "fix".to_owned(),
        ]
    );
}
