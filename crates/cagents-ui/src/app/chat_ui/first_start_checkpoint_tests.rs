use super::tests::{
    assert_send_refusal, chat_runtime as runtime, chat_runtime_mut as runtime_mut,
    report_codex_quota,
};
use super::*;
use crate::app::workspace_model_sync::{ModelRequest, ModelUpdate, test_server};
use crate::workspace_model::{
    ModelEdit,
    delta::{EditEffects, EditReceipt, ViewRevision},
    views::View,
};
use cagents_conversation_history::wire::DraftPermissionResolution;

fn fixture() -> (Cagents, tempfile::TempDir, CardId, Target) {
    fixture_for_provider(Provider::Codex)
}

fn fixture_for_provider(provider: Provider) -> (Cagents, tempfile::TempDir, CardId, Target) {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let directory = tempfile::tempdir().unwrap();
    let (writer, _) = crate::session::SessionRuntime::open(
        directory.path().join("state.sqlite3"),
        crate::model::BootId::new("first-start-checkpoint"),
    )
    .unwrap();
    app.session = Some(writer);
    let source = fresh_chat_session(
        provider,
        TerminalId::new(),
        directory.path().to_owned(),
        &Account::system(provider),
        false,
    )
    .unwrap();
    drop(app.insert_chat_card(source, None, None));
    let card = app.workspace.focused().unwrap();
    let target = runtime(&app, card).target;
    let draft = match app.cards.get_mut(&card).unwrap() {
        CardRuntime::Chat(runtime) => runtime,
        _ => unreachable!(),
    };
    draft.replace_draft(text_editor::Content::with_text(
        "First prompt remains local",
    ));
    draft.attachments.push(Attachment {
        path: directory.path().join("first-image.png"),
        reference: Some(chat::ImageReference {
            id: uuid::Uuid::new_v4(),
            number: 1,
            device: uuid::Uuid::new_v4(),
            name: "first-image.png".into(),
            sha256: "a".repeat(64),
            extension: "png".into(),
        }),
    });
    app.persist();
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    (app, directory, card, target)
}

/// Drive only the save Task. Provider-start Tasks returned by the reducer
/// below are deliberately not polled against a user's daemon or executable.
pub(super) fn checkpoint(
    task: Task<Message>,
) -> (
    Target,
    uuid::Uuid,
    Result<(), crate::session::PaneSaveRefusal>,
) {
    use cosmic::iced::futures::StreamExt;
    // Some existing UI parents run inside Tokio. An owned joined thread
    // keeps this save-only executor independent of that caller's runtime.
    std::thread::spawn(move || {
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        executor.block_on(async {
            let mut stream = cosmic::iced::runtime::task::into_stream(task).expect("save Task");
            while let Some(action) = tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .expect("real writer must settle")
            {
                if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(
                    Message::ChatUi(Action::DraftStartCheckpointed(target, attempt, result)),
                )) = action
                {
                    return (target, attempt, result);
                }
            }
            panic!("save Task did not return its checkpoint result")
        })
    })
    .join()
    .expect("save-only fixture executor must finish")
}

fn stored(app: &Cagents, card: CardId) -> chat::Session {
    let card = app
        .session
        .as_ref()
        .unwrap()
        .operation_store()
        .load_card(card, None)
        .unwrap()
        .unwrap();
    match card.kind {
        CardKind::Chat(session) => session,
        _ => panic!("stored card must be chat"),
    }
}

/// Shares `channel` with the registry the way a window does: its save sends
/// the channel's seed, and the registry acknowledges it listing `card`. A
/// first send there then starts without waiting for the channel to load.
fn shared_channel(
    app: &mut Cagents,
    channel: crate::model::ChannelId,
    card: CardId,
) -> crate::app::workspace_model_sync::TestModelRequests {
    use crate::workspace_model::views::{Pane, Scope};
    let scope = Scope::Channel(channel);
    let (published, requests) = test_model_channel();
    app.workspace_model_tx = published;
    app.persist();
    let seed = requests.try_recv().expect("the save publishes its seed");
    assert!(matches!(&seed, ModelEdit::SeedView { scope: published, .. } if *published == scope));
    let mut view = View::empty(channel);
    view.revision = 1;
    view.panes
        .push(Pane::from_card(app.card_state(card).unwrap(), None).unwrap());
    acknowledge_seed(app, seed, view);
    requests
}

fn acknowledge_seed(app: &mut Cagents, edit: ModelEdit, view: View) {
    let mut request = ModelRequest::from(edit);
    request.seed_attempt = Some(app.shared_views.seed_attempts[&view.scope]);
    let receipt = test_server::published(
        request,
        EditReceipt {
            identity: app.workspace_model.identity,
            sequence: app.workspace_model.sequence + 1,
            effects: EditEffects {
                views: vec![ViewRevision {
                    scope: view.scope.clone(),
                    before: None,
                    after: Some(view.revision),
                }],
                ..EditEffects::default()
            },
        },
        vec![view],
    );
    drop(app.apply_workspace_model_update(receipt));
}

fn no_starter(app: &Cagents, card: CardId) {
    assert!(!matches!(
        app.chat_ui.phases.get(&card),
        Some(Phase::Starting(_))
    ));
    assert!(runtime(app, card).handle().is_none());
    assert!(runtime(app, card).queued.is_none());
    assert!(
        app.chat_ui.abandoned.is_empty(),
        "a save is not a provider actor"
    );
}

#[test]
fn a_device_first_send_waits_for_the_current_permission_answer() {
    const DRAFT: &str = "First prompt remains local";
    // Reads count up from zero, so none that the app starts has this number.
    const FIRST_READ: u64 = u64::MAX;
    for (mode, apply_remembered) in [("acceptEdits", false), ("bypassPermissions", true)] {
        let (mut app, _directory, card, target) = fixture_for_provider(Provider::Claude);
        let mut source = runtime(&app, card).session.clone();
        let provider = source.launch.provider;
        let recipe = &mut source.launch.recipe;
        recipe.environment.insert(
            REMEMBERED_DRAFT_PERMISSION.into(),
            "bypassPermissions".into(),
        );
        // A draft saved by an older window may already carry the override.
        set_draft_permission_mode(recipe, provider, "bypassPermissions");
        let draft = app.chat_card_runtime_mut(target).unwrap();
        draft.session = source.clone();
        draft
            .draft_permission
            .select(provider, &source.launch.recipe, None);
        draft.draft_permission.pending = Some(FIRST_READ);
        Arc::make_mut(&mut draft.snapshot).permission_mode = None;
        let attachments = draft.attachments.clone();
        app.replace_chat_conversation(card, source.clone());
        let backend = Some(("device".into(), "fixture-host".into(), "fixture-key".into()));

        // A read started for a previous recipe must fulfill neither this
        // draft's preview nor its authority to start a conversation.
        drop(app.handle_chat_ui(Action::DraftPermissionResolved(
            target,
            1,
            DraftPermissionReading::Device(DraftPermissionResolution {
                mode: Some("bypassPermissions".into()),
                apply_remembered: true,
            }),
        )));
        assert_send_refusal(
            target,
            SendRefusal::DevicePermissionUnconfirmed,
            DRAFT,
            || {
                drop(app.start_chat_draft_on(target, None, backend.clone()));
            },
        );
        let draft = runtime(&app, card);
        assert!(
            draft
                .composer_note()
                .unwrap()
                .contains("Checking permission settings on the device")
        );
        assert_eq!(draft.snapshot.permission_mode, None);
        assert_eq!(draft.composer.text(), "First prompt remains local");
        assert_eq!(draft.attachments, attachments);
        assert!(!app.chat_ui.draft_checkpoints.contains_key(&card));
        no_starter(&app, card);

        // The declined send asked the device again. What the read before it
        // is told no longer counts.
        let asked = draft.draft_permission.pending.unwrap();
        assert_ne!(asked, FIRST_READ);
        drop(app.handle_chat_ui(Action::DraftPermissionResolved(
            target,
            FIRST_READ,
            DraftPermissionReading::Device(DraftPermissionResolution {
                mode: Some("bypassPermissions".into()),
                apply_remembered: true,
            }),
        )));
        let draft = runtime(&app, card);
        assert_eq!(draft.draft_permission.pending, Some(asked));
        assert_eq!(draft.chosen_permission_mode(), None);
        assert_eq!(draft.session, source);

        drop(app.handle_chat_ui(Action::DraftPermissionResolved(
            target,
            asked,
            DraftPermissionReading::Device(DraftPermissionResolution {
                mode: None,
                apply_remembered: false,
            }),
        )));
        assert_send_refusal(
            target,
            SendRefusal::DevicePermissionUnconfirmed,
            DRAFT,
            || {
                drop(app.start_chat_draft_on(target, None, backend.clone()));
            },
        );
        let draft = runtime(&app, card);
        assert!(
            draft
                .composer_note()
                .unwrap()
                .contains("Choose this chat's permissions")
        );
        assert_eq!(draft.chosen_permission_mode(), None);
        assert_eq!(draft.session, source);
        assert_eq!(draft.composer.text(), "First prompt remains local");
        assert_eq!(draft.attachments, attachments);
        assert!(!app.chat_ui.draft_checkpoints.contains_key(&card));
        no_starter(&app, card);

        app.chat_card_runtime_mut(target)
            .unwrap()
            .draft_permission
            .pending = Some(3);
        drop(app.handle_chat_ui(Action::DraftPermissionResolved(
            target,
            3,
            DraftPermissionReading::Device(DraftPermissionResolution {
                mode: Some(mode.into()),
                apply_remembered,
            }),
        )));
        assert_eq!(runtime(&app, card).chosen_permission_mode(), Some(mode));
        assert_eq!(runtime(&app, card).session, source);
        drop(app.start_chat_draft_on(target, None, backend));
        let pending = &app.chat_ui.draft_checkpoints[&card];
        assert_eq!(pending.source, source);
        assert_ne!(pending.candidate.id, source.id);
        assert_eq!(pending.text, "First prompt remains local");
        assert_eq!(pending.attachments, attachments);
        assert_eq!(pending.expected_permission.as_deref(), Some(mode));
        let candidate = &pending.candidate.launch.recipe;
        assert_eq!(
            recipe_permission_mode(candidate, provider),
            PermissionPreview::Known(Some(mode.into())),
        );
        assert!(
            !candidate
                .environment
                .contains_key(REMEMBERED_DRAFT_PERMISSION)
        );
    }
}

/// Prepare the reply to a permission query without contacting a device.
fn check_device_account(app: &mut Cagents, target: Target) -> DeviceDraftStartPermission {
    let current = Account::system(Provider::Codex).id();
    let alternate = app.account_ui.add_managed_fixture(Provider::Codex, 105);
    report_codex_quota(app, &current, false);
    report_codex_quota(app, &alternate, true);

    let shown = "read-only".to_owned();
    let draft = app.chat_card_runtime_mut(target).unwrap();
    Arc::make_mut(&mut draft.snapshot).permission_mode = Some(shown.clone());
    draft
        .session
        .launch
        .recipe
        .environment
        .insert(account::routing::AUTOMATIC_MARKER.into(), "1".into());
    let source = draft.session.clone();
    app.replace_chat_conversation(target.card, source.clone());
    assert!(app.draft_routes_through_daemon(target));
    let source_account = app.known_account(&current).unwrap();
    let account = app
        .available_routing_account(&source_account, None, None)
        .unwrap();
    assert_eq!(account.id(), alternate);

    let mut candidate = source.clone();
    candidate.id = TerminalId::new();
    bind_chat_account(&mut candidate.launch.recipe, &account).unwrap();
    let draft = runtime(app, target.card);
    let text = draft.composer.text();
    let checkpoint = DraftStartCheckpoint {
        target,
        attempt: uuid::Uuid::new_v4(),
        source,
        candidate,
        writer: Arc::downgrade(&app.session.as_ref().unwrap().operation_store()),
        registry: app.workspace_model.identity,
        scope: app.draft_start_scope(target.card),
        backend: draft_start_backend(),
        revision: draft.revision,
        resolved_text: text.clone(),
        text,
        attachments: draft.attachments.clone(),
        model: draft
            .snapshot
            .selected_model
            .clone()
            .map(|model| (model, draft.snapshot.reasoning.clone())),
        expected_permission: Some(shown.clone()),
        unnamed_arguments: None,
        unread_account: false,
        automatic_account: true,
    };
    drop(app.check_device_draft_start(checkpoint.clone(), shown.clone(), account.clone()));
    DeviceDraftStartPermission {
        checkpoint,
        shown,
        account,
    }
}

#[test]
fn device_account_permission_check_records_why_the_first_send_stopped() {
    enum DuringCheck {
        DraftEdited,
        AccountChanged,
        ModeChanged,
        QueryFailed,
        ModeUnavailable,
    }

    for change in [
        DuringCheck::DraftEdited,
        DuringCheck::AccountChanged,
        DuringCheck::ModeChanged,
        DuringCheck::QueryFailed,
        DuringCheck::ModeUnavailable,
    ] {
        let (mut app, _directory, card, target) = fixture();
        let mut checked = check_device_account(&mut app, target);
        let source = checked.checkpoint.source.clone();
        let same_mode = DraftPermissionResolution {
            mode: Some(checked.shown.clone()),
            apply_remembered: true,
        };
        let (reason, note, resolution) = match change {
            DuringCheck::DraftEdited => {
                app.chat_card_runtime_mut(target)
                    .unwrap()
                    .replace_draft(text_editor::Content::with_text("Edited during check"));
                (
                    SendRefusal::StaleComposer,
                    "The draft changed",
                    Ok(same_mode),
                )
            }
            DuringCheck::AccountChanged => {
                // As one linked to another home since the check began.
                checked.account.home = account::AccountHome::Managed {
                    key: uuid::Uuid::from_u128(105),
                    path: "/relinked/other-home".into(),
                };
                (
                    SendRefusal::AccountUnavailable,
                    "The available account changed",
                    Ok(same_mode),
                )
            }
            DuringCheck::ModeChanged => {
                let draft = app.chat_card_runtime_mut(target).unwrap();
                Arc::make_mut(&mut draft.snapshot).permission_mode = Some("workspace-write".into());
                (
                    SendRefusal::PermissionModeChanged,
                    "The permissions changed",
                    Ok(same_mode),
                )
            }
            DuringCheck::QueryFailed => (
                SendRefusal::DevicePermissionUnconfirmed,
                "couldn't check",
                Err("simulated device query failure".into()),
            ),
            DuringCheck::ModeUnavailable => (
                SendRefusal::PermissionModeChanged,
                "couldn't keep",
                Ok(DraftPermissionResolution {
                    mode: Some("workspace-write".into()),
                    apply_remembered: false,
                }),
            ),
        };
        let draft = runtime(&app, card);
        let text = draft.composer.text();
        let attachments = draft.attachments.clone();
        assert_send_refusal(target, reason, &text, || {
            drop(
                app.handle_chat_ui(Action::DeviceDraftStartPermissionChecked(
                    Box::new(checked),
                    resolution,
                )),
            );
        });
        let draft = runtime(&app, card);
        assert_eq!(draft.draft_permission.checking_start, None);
        assert!(draft.composer_note().unwrap().contains(note));
        assert_eq!(draft.session, source);
        assert_eq!(draft.composer.text(), text);
        assert_eq!(draft.attachments, attachments);
        assert!(!app.chat_ui.draft_checkpoints.contains_key(&card));
        no_starter(&app, card);
    }
}

/// The draft was read before its project was trusted in Codex's own terminal.
/// What reads "Read only" starts that way, though nobody chose it.
#[test]
fn a_codex_draft_shown_as_read_only_starts_so_after_its_project_is_trusted() {
    let device = Some(("device".into(), "fixture-host".into(), "fixture-key".into()));
    for (backend, cancelled) in [(None, true), (None, false), (device, true)] {
        let (mut app, directory, card, target) = fixture_for_provider(Provider::Codex);
        let provider = Provider::Codex;
        let project = directory.path().canonicalize().unwrap();
        let home = project.join("codex");
        std::fs::create_dir(&home).unwrap();
        let draft = app.chat_card_runtime_mut(target).unwrap();
        let recipe = &mut draft.session.launch.recipe;
        recipe.working_directory.clone_from(&project);
        recipe
            .environment
            .insert("CODEX_HOME".into(), home.display().to_string());
        let source = draft.session.clone();
        app.replace_chat_conversation(card, source.clone());
        drop(app.load_draft_permission(target));
        let read = runtime(&app, card).draft_permission.pending.unwrap();
        drop(app.handle_chat_ui(Action::DraftPermissionResolved(
            target,
            read,
            DraftPermissionReading::Preview(draft_permission_mode(&source.launch.recipe, provider)),
        )));
        assert_eq!(
            runtime(&app, card).chosen_permission_mode(),
            Some("readOnly")
        );

        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
                project.display()
            ),
        )
        .unwrap();
        assert_ne!(
            draft_permission_mode(&source.launch.recipe, provider).as_deref(),
            Some("readOnly"),
            "the launch alone would now allow more"
        );

        let (target, attempt, result) = checkpoint(app.start_chat_draft_on(target, None, backend));
        let pending = &app.chat_ui.draft_checkpoints[&card];
        assert_eq!(pending.source, source);
        let arguments = &pending.candidate.launch.recipe.arguments;
        // Nobody chose an approval policy, and one named here would replace a
        // stricter one.
        let mut named = source.launch.recipe.arguments.clone();
        named.extend(["--sandbox".into(), "read-only".into()]);
        assert_eq!(*arguments, named);
        assert!(!runtime(&app, card).draft_mode_chosen);
        assert_eq!(app.settings.chat_permission_mode(provider), None);

        // No device is selected here, and what follows is the same on one.
        app.chat_ui
            .draft_checkpoints
            .get_mut(&card)
            .unwrap()
            .backend = None;
        // Its message comes back to a draft that still chose no mode, saved
        // as it is shown, so that the next Send finds the two alike.
        drop(app.draft_start_checkpointed(target, attempt, result));
        assert!(runtime(&app, card).queued.is_some());
        if cancelled {
            drop(app.handle_chat_ui(Action::CancelQueued(target)));
        } else {
            let start = app.chat_ui.attempt(card).unwrap().target;
            drop(app.handle_chat_ui(Action::Ready(
                start,
                Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
                    "simulated failed start",
                )))))),
            )));
        }
        let draft = runtime(&app, card);
        assert!(draft.is_draft());
        assert!(draft.queued.is_none());
        assert_eq!(draft.composer.text(), "First prompt remains local");
        assert_eq!(draft.session.launch.recipe, source.launch.recipe);
        assert_eq!(draft.chosen_permission_mode(), Some("readOnly"));
        assert!(!draft.draft_mode_chosen);
        assert!(matches!(
            &app.card_state(card).unwrap().kind,
            CardKind::Chat(saved) if *saved == draft.session
        ));
        assert_eq!(app.settings.chat_permission_mode(provider), None);
    }
}

/// The account a device's daemon chose keeps the draft once its permissions
/// are checked, though the one the draft shows has usage left too.
#[test]
fn a_device_draft_starts_on_the_checked_account_while_its_own_has_usage() {
    let (mut app, _directory, card, target) = fixture();
    let checked = check_device_account(&mut app, target);
    let chosen = checked.account.id();
    let candidate = checked.checkpoint.candidate.id;
    let shown = checked.shown.clone();
    report_codex_quota(&mut app, &Account::system(Provider::Codex).id(), true);

    drop(
        app.handle_chat_ui(Action::DeviceDraftStartPermissionChecked(
            Box::new(checked),
            Ok(DraftPermissionResolution {
                mode: Some(shown.clone()),
                apply_remembered: true,
            }),
        )),
    );
    let pending = &app.chat_ui.draft_checkpoints[&card];
    assert_eq!(pending.candidate.id, candidate);
    assert_eq!(
        app.chat_account(Provider::Codex, &pending.candidate.launch.recipe),
        Some(chosen)
    );
    assert_eq!(pending.expected_permission, Some(shown));
}

/// A draft that names a skill starts on the account it shows when the one
/// chosen for it can't keep its permissions. Once its own is out, the message
/// is kept.
#[test]
fn a_skill_draft_stays_where_the_chosen_account_cannot_keep_its_permissions() {
    for (on_device, has_usage) in [(true, true), (true, false), (false, true), (false, false)] {
        let (mut app, _directory, card, target) = fixture();
        let draft = app.chat_card_runtime_mut(target).unwrap();
        Arc::make_mut(&mut draft.snapshot).skills = vec![chat::Skill {
            name: "review".into(),
            description: String::new(),
            invocation: "/review".into(),
        }];
        draft.replace_draft(text_editor::Content::with_text("/review the layout"));
        let checked = check_device_account(&mut app, target);
        let candidate = checked.checkpoint.candidate.id;
        let shown = Account::system(Provider::Codex).id();
        if has_usage {
            report_codex_quota(&mut app, &shown, true);
        }
        let action = if on_device {
            Action::DeviceDraftStartPermissionChecked(
                Box::new(checked),
                Ok(DraftPermissionResolution {
                    mode: None,
                    apply_remembered: false,
                }),
            )
        } else {
            Action::LocalDraftStartPermissionChecked(
                Box::new(LocalDraftStartPermission {
                    checkpoint: checked.checkpoint,
                    requested: checked.shown.clone(),
                    shown: Some(checked.shown),
                    account: Some(checked.account),
                }),
                LocalDraftPermissionResolution {
                    mode: None,
                    apply_remembered: false,
                },
            )
        };
        drop(app.handle_chat_ui(action));

        let pending = app.chat_ui.draft_checkpoints.get(&card);
        if has_usage {
            let pending = pending.expect("the draft starts");
            assert_eq!(pending.candidate.id, candidate);
            assert_eq!(
                app.chat_account(Provider::Codex, &pending.candidate.launch.recipe),
                Some(shown)
            );
        } else {
            assert!(pending.is_none());
            let draft = runtime(&app, card);
            assert_eq!(draft.composer.text().trim(), "/review the layout");
            assert!(draft.composer_note().unwrap().contains("couldn't keep"));
        }
    }
}

/// A Codex draft whose mode comes from its own account's configuration takes
/// no mode to one the window found, which may be stricter. A draft that names
/// a skill, or is a device's, is no exception, and its saved launch stays.
#[test]
fn a_codex_draft_names_no_mode_on_another_account_for_its_skill_or_device() {
    let device = Some(("device".into(), "fixture-host".into(), "fixture-key".into()));
    for (backend, skill) in [(None, true), (device.clone(), false), (device, true)] {
        for shown in ["readOnly", "workspaceWrite"] {
            let (mut app, _directory, card, target) = fixture_for_provider(Provider::Codex);
            let provider = Provider::Codex;
            let other = app.account_ui.add_managed_fixture(provider, 105);
            let other = app.known_account(&other).unwrap();
            let draft = app.chat_card_runtime_mut(target).unwrap();
            let snapshot = Arc::make_mut(&mut draft.snapshot);
            snapshot.permission_mode = Some(shown.into());
            if skill {
                snapshot.skills = vec![chat::Skill {
                    name: "review".into(),
                    description: String::new(),
                    invocation: "/review".into(),
                }];
                draft.replace_draft(text_editor::Content::with_text("/review the layout"));
            }
            let source = draft.session.clone();

            drop(app.start_chat_draft_on(target, Some(other.clone()), backend.clone()));
            let pending = &app.chat_ui.draft_checkpoints[&card];
            let recipe = &pending.candidate.launch.recipe;
            assert_eq!(app.chat_account(provider, recipe), Some(other.id()));
            assert_eq!(
                recipe_permission_mode(recipe, provider),
                PermissionPreview::ReadConfig,
                "{shown}"
            );
            assert_eq!(pending.unnamed_arguments, None);
            // Codex says what it started in before it gets the message.
            assert_eq!(pending.expected_permission.as_deref(), Some(shown));
            let draft = runtime(&app, card);
            assert_eq!(draft.session, source);
            assert!(!draft.draft_mode_chosen);
        }
    }
}

/// A draft can't go to another of a device's accounts, whose default may
/// allow more, before the device has said what this one's allows.
#[test]
fn a_device_draft_changes_accounts_only_once_its_permissions_are_known() {
    for provider in [Provider::Claude, Provider::Codex] {
        let (mut app, _directory, card, target) = fixture_for_provider(provider);
        let alternate = app.account_ui.add_managed_fixture(provider, 105);
        let alternate = app.known_account(&alternate).unwrap();
        let draft = app.chat_card_runtime_mut(target).unwrap();
        Arc::make_mut(&mut draft.snapshot).permission_mode = None;
        draft.draft_permission.pending = Some(1);
        let backend = Some(("device".into(), "fixture-host".into(), "fixture-key".into()));

        let text = runtime(&app, card).composer.text();
        assert_send_refusal(
            target,
            SendRefusal::DevicePermissionUnconfirmed,
            &text,
            || drop(app.start_chat_draft_on(target, Some(alternate), backend)),
        );
        assert_eq!(runtime(&app, card).composer.text(), text);
        assert!(!app.chat_ui.draft_checkpoints.contains_key(&card));
        no_starter(&app, card);
    }
}

#[test]
fn a_device_first_send_without_permission_confirmation_returns_to_the_composer() {
    let (mut app, _directory, card, target) = fixture_for_provider(Provider::Codex);
    let (target, attempt, result) = checkpoint(app.start_chat_draft(target));
    drop(app.draft_start_checkpointed(target, attempt, result));
    let start = app.chat_ui.attempt(card).unwrap().target;
    let queued = app
        .chat_card_runtime_mut(target)
        .unwrap()
        .queued
        .as_mut()
        .unwrap();
    queued.expected_permission = Some("read-only".into());

    let handle = super::tests::fixture_handle(&app, card, None);
    handle.replace_snapshot_for_test(Snapshot {
        ready: true,
        permission_mode: None,
        ..Default::default()
    });
    drop(app.handle_chat_ui(Action::Ready(
        start,
        Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
    )));
    let current = runtime(&app, card).target;
    drop(app.dispatch_queued(current));

    let draft = runtime(&app, card);
    assert!(draft.is_draft());
    assert_eq!(draft.composer.text(), "First prompt remains local");
    assert!(draft.queued.is_none());
    assert!(draft.commands.is_idle());
    assert!(
        draft
            .error
            .as_deref()
            .is_some_and(|error| error.contains("couldn't confirm"))
    );
}

#[test]
fn cancelling_a_local_only_device_first_send_restores_its_inherited_recipe() {
    let (mut app, _directory, card, target) = fixture_for_provider(Provider::Claude);
    let (target, attempt, result) = checkpoint(app.start_chat_draft(target));
    drop(app.draft_start_checkpointed(target, attempt, result));
    let queued = app
        .chat_card_runtime_mut(target)
        .unwrap()
        .queued
        .as_mut()
        .unwrap();
    assert!(queued.shared_source.is_none());
    let mut inherited = queued.draft.launch.recipe.clone();
    inherited.environment.insert(
        REMEMBERED_DRAFT_PERMISSION.into(),
        "bypassPermissions".into(),
    );
    queued.device_draft_recipe = Some(inherited.clone());

    drop(app.handle_chat_ui(Action::CancelQueued(target)));
    let draft = runtime(&app, card);
    assert_eq!(draft.composer.text(), "First prompt remains local");
    assert_eq!(draft.session.launch.recipe, inherited);
    assert!(matches!(
        &app.card_state(card).unwrap().kind,
        CardKind::Chat(saved) if saved.launch.recipe == inherited
    ));
    assert!(draft.queued.is_none());
}

#[test]
fn an_unavailable_registry_returns_first_messages_and_keeps_their_saved_drafts() {
    for (waiting_for_channel, reconnects_before_receipt) in
        [(false, false), (false, true), (true, false)]
    {
        let (mut app, _directory, card, composer) = fixture();
        let source = runtime(&app, card).session.clone();
        let images = runtime(&app, card).attachments.clone();
        if waiting_for_channel {
            Arc::make_mut(&mut app.durable)
                .channels
                .push(crate::model::ProjectChannel {
                    id: crate::model::ChannelId::new(),
                    project_id: crate::model::ProjectId::new(),
                    title: "Waiting channel".into(),
                    title_source: Default::default(),
                    ordinal: 1,
                    shared: false,
                    cards: vec![card],
                    focused: Some(card),
                    checkout: None,
                });
            app.workspace_model.identity = crate::workspace_model::NO_REGISTRY;
        }
        let connected_model = reconnects_before_receipt.then(|| {
            let model = crate::workspace_model::WorkspaceModel {
                identity: uuid::Uuid::new_v4(),
                ..Default::default()
            };
            drop(app.apply_workspace_model_update(test_server::connected(model.clone())));
            model
        });
        let (target, attempt, result) = checkpoint(app.start_chat_draft(composer));
        assert!(result.is_ok(), "{result:?}");
        if waiting_for_channel {
            drop(app.draft_start_checkpointed(target, attempt, Ok(())));
            assert!(app.first_send_held(card));
        }

        drop(app.update(Message::WorkspaceModelObserved(Box::new(
            test_server::unavailable_registry(),
        ))));
        assert!(!app.chat_ui.draft_checkpoints.contains_key(&card));
        if let Some(model) = connected_model {
            drop(app.apply_workspace_model_update(test_server::connected(model)));
            assert!(!app.shared_views.registry_unavailable);
        }
        if !waiting_for_channel {
            drop(app.draft_start_checkpointed(target, attempt, Ok(())));
        }
        assert!(!app.first_send_held(card));
        assert!(!app.chat_start_pending(card));
        assert!(!app.chat_composer_read_only(card));
        no_starter(&app, card);
        assert_eq!(runtime(&app, card).session, source);
        assert_eq!(
            runtime(&app, card).composer.text(),
            "First prompt remains local"
        );
        assert_eq!(runtime(&app, card).attachments, images);
        assert_eq!(
            runtime(&app, card).error.as_deref(),
            Some(FIRST_SEND_WORKSPACE_UNAVAILABLE)
        );

        if !reconnects_before_receipt {
            let retry = app.start_chat_draft(composer);
            assert_eq!(retry.units(), 0);
            assert!(!app.chat_ui.draft_checkpoints.contains_key(&card));
            assert_eq!(
                runtime(&app, card).composer_note(),
                Some(FIRST_SEND_WORKSPACE_UNAVAILABLE)
            );
        }
        let writer = app.session.as_ref().unwrap();
        writer.flush(Duration::from_secs(5)).unwrap();
        assert_eq!(stored(&app, card), source);
        let saved = writer
            .operation_store()
            .load_workspace(app.durable.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(saved.chat_drafts[&card], "First prompt remains local");
        assert_eq!(saved.chat_draft_attachments[&card], images);
    }
}

#[test]
fn a_writer_recovery_that_loses_its_registry_returns_waiting_first_sends() {
    for waiting_for_channel in [false, true] {
        let (mut app, _directory, card, composer) = fixture();
        let source = runtime(&app, card).session.clone();
        let images = runtime(&app, card).attachments.clone();
        let model = crate::workspace_model::WorkspaceModel {
            identity: uuid::Uuid::new_v4(),
            ..Default::default()
        };

        if waiting_for_channel {
            Arc::make_mut(&mut app.durable)
                .channels
                .push(crate::model::ProjectChannel {
                    id: crate::model::ChannelId::new(),
                    project_id: crate::model::ProjectId::new(),
                    title: "Waiting channel".into(),
                    title_source: Default::default(),
                    ordinal: 1,
                    shared: false,
                    cards: vec![card],
                    focused: Some(card),
                    checkout: None,
                });
            app.workspace_model.identity = crate::workspace_model::NO_REGISTRY;
            Arc::make_mut(&mut app.durable).workspace_model_identity = Some(model.identity);
        } else {
            drop(app.apply_workspace_model_update(test_server::connected(model.clone())));
        }
        let (target, attempt, result) = checkpoint(app.start_chat_draft(composer));
        assert!(result.is_ok(), "{result:?}");
        if waiting_for_channel {
            drop(app.draft_start_checkpointed(target, attempt, Ok(())));
            assert!(app.first_send_held(card));
        }
        drop(
            app.apply_workspace_model_update(ModelUpdate::ConnectedReopening {
                model: model.clone(),
                closed: vec![],
                proof: crate::model::HostSessionProof {
                    host_session_id: "recovering-session".into(),
                    boot_id: "recovering-boot".into(),
                    host_incarnation: "recovering-incarnation".into(),
                },
            }),
        );
        assert!(app.workspace_write_held());
        if waiting_for_channel {
            assert!(app.first_send_held(card));
        } else {
            assert!(app.chat_ui.draft_checkpoints.contains_key(&card));
        }

        drop(app.update(Message::WorkspaceModelObserved(Box::new(
            test_server::unavailable_registry(),
        ))));
        assert!(app.workspace_write_held());
        assert!(!app.shared_views.registry_unavailable);
        assert!(!app.first_send_held(card));
        assert!(!app.chat_ui.draft_checkpoints.contains_key(&card));

        drop(app.apply_workspace_model_update(test_server::connected(model)));
        if !waiting_for_channel {
            drop(app.draft_start_checkpointed(target, attempt, Ok(())));
        }
        assert!(!app.workspace_write_held());
        assert!(!app.chat_start_pending(card));
        assert!(!app.chat_composer_read_only(card));
        no_starter(&app, card);
        assert_eq!(runtime(&app, card).session, source);
        assert_eq!(
            runtime(&app, card).composer.text(),
            "First prompt remains local"
        );
        assert_eq!(runtime(&app, card).attachments, images);
        assert_eq!(
            runtime(&app, card).error.as_deref(),
            Some(FIRST_SEND_WORKSPACE_UNAVAILABLE)
        );

        let writer = app.session.as_ref().unwrap();
        writer.flush(Duration::from_secs(5)).unwrap();
        assert_eq!(stored(&app, card), source);
        let saved = writer
            .operation_store()
            .load_workspace(app.durable.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(saved.chat_drafts[&card], "First prompt remains local");
        assert_eq!(saved.chat_draft_attachments[&card], images);
    }
}

#[test]
fn first_start_waits_for_real_identity_and_prompt_checkpoint_before_publishing_or_starting() {
    let (mut app, _directory, card, target) = fixture();
    let source = runtime(&app, card).session.clone();
    let images = runtime(&app, card).attachments.clone();
    let channel = crate::model::ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            id: channel,
            project_id: crate::model::ProjectId::new(),
            title: "Checkpoint scope".into(),
            title_source: Default::default(),
            ordinal: 1,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let (published, requests) = test_model_channel();
    app.workspace_model_tx = published;
    let task = app.start_chat_draft(target);
    let candidate = app.chat_ui.draft_checkpoints[&card].candidate.clone();
    assert_ne!(candidate.id, source.id);
    assert!(matches!(
        app.chat_ui.phases.get(&card),
        Some(Phase::SavingDraft { .. })
    ));
    assert_eq!(runtime(&app, card).session, source);
    assert!(matches!(&app.card_state(card).unwrap().kind, CardKind::Chat(s) if s == &source));
    assert_eq!(
        runtime(&app, card).composer.text(),
        "First prompt remains local"
    );
    assert_eq!(runtime(&app, card).attachments, images);
    assert!(runtime(&app, card).queued.is_none());
    // An unrelated autosave still stores B but never publishes B as the
    // window's shared/public source before its writer receipt.
    app.persist();
    let publication = requests
        .try_recv()
        .expect("ordinary persist emits its real SeedView");
    let seeded = match &publication {
        ModelEdit::SeedView { panes, .. } => {
            let pane = panes
                .iter()
                .find(|pane| pane.id == card)
                .expect("real shared pane");
            assert!(matches!(&pane.kind, CardKind::Chat(session) if session == &source));
            assert!(!panes.iter().any(
                |pane| matches!(&pane.kind, CardKind::Chat(session) if session.id == candidate.id)
            ));
            panes.clone()
        }
        other => panic!("expected real A seed, got {other:?}"),
    };
    let (target, attempt, result) = checkpoint(task);
    assert!(result.is_ok(), "{result:?}");
    let saved = stored(&app, card);
    assert_eq!(saved.id, candidate.id);
    assert!(saved.is_unstarted());
    let store = app.session.as_ref().unwrap().operation_store();
    let restored = store.load_workspace(app.durable.id, None).unwrap().unwrap();
    assert_eq!(restored.chat_drafts[&card], "First prompt remains local");
    assert_eq!(restored.chat_draft_attachments[&card], images);
    assert_eq!(runtime(&app, card).session, source);
    // The project list, clicked open as the message went, is not drawn once the
    // chat starts, so it must not go on taking the composer's Enter.
    runtime_mut(&mut app, card).scope_picker = Some(new_chat_scope::ScopePicker {
        kind: new_chat_scope::ScopeKind::Project,
        query: None,
    });
    assert!(runtime(&app, card).has_open_menu());
    let start = app.draft_start_checkpointed(target, attempt, result);
    assert!(!runtime(&app, card).has_open_menu());
    // The channel's seed is still unacknowledged, so the registry does not
    // list the pane yet: the message waits for it rather than starting.
    assert!(app.first_send_held(card));
    assert!(!matches!(
        app.chat_ui.phases.get(&card),
        Some(Phase::Starting(_))
    ));
    assert_eq!(
        runtime(&app, card)
            .queued
            .as_ref()
            .unwrap()
            .prompt
            .source
            .text(),
        "First prompt remains local"
    );
    assert_eq!(
        runtime(&app, card)
            .queued
            .as_ref()
            .unwrap()
            .prompt
            .attachments,
        images
    );
    assert!(
        matches!(&app.card_state(card).unwrap().kind, CardKind::Chat(s) if s.id == candidate.id)
    );
    // Even while the provider-start Task has not been polled, another save
    // retains the queued first message rather than silently clearing it.
    let recovery = app.persistent_workspace();
    assert_eq!(recovery.chat_drafts[&card], "First prompt remains local");
    assert_eq!(recovery.chat_draft_attachments[&card], images);
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let restored = store.load_workspace(app.durable.id, None).unwrap().unwrap();
    assert!(
        matches!(&restored.cards.iter().find(|state| state.id == card).unwrap().kind,
        CardKind::Chat(session) if session == &candidate)
    );
    assert_eq!(restored.chat_drafts[&card], "First prompt remains local");
    assert_eq!(restored.chat_draft_attachments[&card], images);
    drop(start);
    // The registry acknowledges the seed it was sent, which admits the
    // channel and starts the candidate that waited for it.
    let mut view = View::empty(channel);
    view.revision = 1;
    view.panes = seeded;
    acknowledge_seed(&mut app, publication, view);
    assert!(!app.first_send_held(card));
    assert!(
        matches!(app.chat_ui.phases.get(&card), Some(Phase::Starting(a)) if a.session.id == candidate.id)
    );
    drop(app.draft_start_checkpointed(target, attempt, Ok(())));
    assert!(
        matches!(app.chat_ui.phases.get(&card), Some(Phase::Starting(a)) if a.session.id == candidate.id)
    );
    // A real start-failure reducer, before any user item was accepted,
    // returns the original captured prompt and images to the composer.
    let started = app.chat_ui.attempt(card).unwrap().target;
    drop(app.handle_chat_ui(Action::Ready(
        started,
        Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
            "fixture start refused",
        )))))),
    )));
    assert_eq!(
        runtime(&app, card).composer.text(),
        "First prompt remains local"
    );
    assert_eq!(runtime(&app, card).attachments, images);
    assert!(runtime(&app, card).queued.is_none());
    app.persist();
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let restored = store.load_workspace(app.durable.id, None).unwrap().unwrap();
    assert_eq!(restored.chat_drafts[&card], "First prompt remains local");
    assert_eq!(restored.chat_draft_attachments[&card], images);
}

#[test]
fn a_catalog_refresh_keeps_the_model_captured_by_a_pending_first_send() {
    let provider = Provider::Claude;
    let (mut app, _directory, card, target) = fixture_for_provider(provider);
    app.settings
        .set_chat_model_preference(provider, Some("remembered".into()), Some("low".into()));
    let inherited = super::tests::new_draft_snapshot(&app, provider);
    app.chat_runtime_mut(target).unwrap().snapshot = Arc::new(inherited);
    let task = app.start_chat_draft(target);
    assert!(app.chat_ui.draft_checkpoints.contains_key(&card));

    drop(app.observe_listed_models(
        provider,
        vec![chat::Model {
            id: "new-catalog-model".into(),
            label: "New catalog model".into(),
            reasoning: vec![],
        }],
        None,
    ));
    let (target, attempt, result) = checkpoint(task);
    assert!(result.is_ok(), "{result:?}");
    drop(app.draft_start_checkpointed(target, attempt, result));
    let runtime = runtime(&app, card);
    assert_eq!(runtime.snapshot.models[0].id, "new-catalog-model");
    assert_eq!(
        runtime.queued.as_ref().unwrap().model,
        Some(("remembered".into(), Some("low".into())))
    );
    assert!(app.chat_ui.attempt(card).is_some());
}

#[test]
fn refused_or_unavailable_first_start_checkpoint_preserves_draft_and_never_starts() {
    for unavailable in [false, true] {
        let (mut app, _directory, card, target) = fixture();
        let source = runtime(&app, card).session.clone();
        let images = runtime(&app, card).attachments.clone();
        if unavailable {
            app.session.as_mut().unwrap().shutdown();
        } else {
            // An actual strict-store mismatch makes the explicit replacement
            // refuse, not a fabricated successful save or relaxed guard.
            let mut foreign = source.clone();
            foreign.id = TerminalId::new();
            app.session
                .as_ref()
                .unwrap()
                .operation_store()
                .replace_chat_identity(card, source.id, &foreign)
                .unwrap();
        }
        let task = app.start_chat_draft(target);
        no_starter(&app, card);
        let (target, attempt, result) = checkpoint(task);
        if unavailable {
            assert!(result.is_err());
        } else {
            // Storage holding another identity is reported as that, not as
            // content the reader could change.
            assert!(
                matches!(
                    &result,
                    Err(crate::session::PaneSaveRefusal::Identity { .. })
                ),
                "{result:?}"
            );
            assert!(
                app.draft_start_save_failure(card, result.as_ref().unwrap_err())
                    .contains("Your draft is kept. Move it to a new chat and send it there.")
            );
        }
        drop(app.draft_start_checkpointed(target, attempt, result));
        no_starter(&app, card);
        assert!(
            app.chat_ui.draft_checkpoints.is_empty(),
            "completed failed captures are released"
        );
        assert_eq!(runtime(&app, card).session, source);
        assert_eq!(
            runtime(&app, card).composer.text(),
            "First prompt remains local"
        );
        assert_eq!(runtime(&app, card).attachments, images);
        assert!(
            runtime(&app, card)
                .error
                .as_ref()
                .unwrap()
                .contains("nothing was started")
        );
    }
    let (mut app, _directory, card, target) = fixture();
    app.session = None;
    drop(app.start_chat_draft(target));
    no_starter(&app, card);
    assert!(app.chat_ui.draft_checkpoints.is_empty());
}

#[test]
fn every_first_save_failure_reads_as_whole_sentences() {
    use crate::session::{PaneSaveRefusal, SaveFailureCategory};

    let (mut app, directory, card, _) = fixture();
    let other = CardId::new();
    // The reasons a writer gives before any storage write, from real
    // writers: one shut down as a window closes, one whose queue was lost.
    let unsaved = |writer: &crate::session::SessionRuntime| match writer.request_pane_flush(card) {
        Err(PaneSaveRefusal::Unsaved(reason)) => reason,
        other => panic!("{other:?}"),
    };
    let mut closed = crate::session::SessionRuntime::open(
        directory.path().join("closed.sqlite3"),
        crate::model::BootId::new("closed"),
    )
    .unwrap()
    .0;
    closed.shutdown();
    let failed = crate::session::SessionRuntime::open(
        directory.path().join("failed.sqlite3"),
        crate::model::BootId::new("failed"),
    )
    .unwrap()
    .0;
    failed.poison_queue_for_test();
    let mut refusals = vec![
        PaneSaveRefusal::Unsaved(unsaved(&closed)),
        PaneSaveRefusal::Unsaved(unsaved(&failed)),
        PaneSaveRefusal::Unsaved(
            "the save had not finished after 30 seconds. Send again to retry.".into(),
        ),
    ];
    let rule = crate::diagnostics::Check::new("a fixture rule");
    for category in [
        SaveFailureCategory::Busy,
        SaveFailureCategory::Conflict,
        SaveFailureCategory::InvalidData,
        SaveFailureCategory::Corrupt,
    ] {
        refusals.push(PaneSaveRefusal::Identity {
            category,
            rule: rule.clone(),
        });
        for pane in [Some(card), Some(other), None] {
            refusals.push(PaneSaveRefusal::Refused {
                pane,
                category,
                rule: rule.clone(),
            });
        }
    }
    // Shown by title, which must not break the sentence around it.
    app.card_state_mut(card).unwrap().title = "Release notes".into();
    refusals.push(PaneSaveRefusal::Refused {
        pane: Some(card),
        category: SaveFailureCategory::InvalidData,
        rule,
    });
    for refusal in &refusals {
        let message = app.draft_start_save_failure(other, refusal);
        assert!(message.ends_with('.'), "{message:?}");
        for sentence in message.split(". ") {
            assert!(
                sentence.starts_with(|first: char| first.is_uppercase()),
                "{sentence:?} in {message:?}"
            );
        }
    }
    let closed_message = app.draft_start_save_failure(card, &refusals[0]);
    assert!(
        closed_message.ends_with("Saving has stopped because cagents is closing this window."),
        "{closed_message:?}"
    );
}

#[test]
fn failed_first_start_save_retries_with_a_fresh_candidate_after_its_cause_is_repaired() {
    let (mut app, _directory, card, target) = fixture();
    let source = runtime(&app, card).session.clone();
    let images = runtime(&app, card).attachments.clone();
    let channel = crate::model::ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            id: channel,
            project_id: ProjectId::new(),
            title: "Retry scope".into(),
            title_source: Default::default(),
            ordinal: 1,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let _requests = shared_channel(&mut app, channel, card);
    let registry = app.workspace_model.identity;
    let store = app.session.as_ref().unwrap().operation_store();
    // The same guarded store seam used by the refusal regression makes the
    // actual writer refuse its first A -> B replacement. Repair only this
    // task-owned fixture's cause through that API; no successful receipt is
    // fabricated and no provider-start Task is polled.
    let mut foreign = source.clone();
    foreign.id = TerminalId::new();
    store
        .replace_chat_identity(card, source.id, &foreign)
        .unwrap();
    let first = app.start_chat_draft(target);
    let candidate = app.chat_ui.draft_checkpoints[&card].candidate.clone();
    let writer = app.chat_ui.draft_checkpoints[&card].writer.clone();
    let (first_target, first_attempt, first_result) = checkpoint(first);
    assert!(first_result.is_err());
    drop(app.draft_start_checkpointed(first_target, first_attempt, first_result.clone()));
    no_starter(&app, card);
    assert_eq!(runtime(&app, card).session, source);
    assert_eq!(
        runtime(&app, card).composer.text(),
        "First prompt remains local"
    );
    assert_eq!(runtime(&app, card).attachments, images);
    assert!(app.chat_ui.draft_checkpoints.is_empty());
    // The failure queued its return to A behind the refused write. Storage
    // still holds the fixture's foreign identity, so that is refused too.
    assert!(
        app.session
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
            .is_err()
    );

    store
        .replace_chat_identity(card, foreign.id, &source)
        .unwrap();
    let retry = app.start_chat_draft(target);
    let pending = &app.chat_ui.draft_checkpoints[&card];
    assert_eq!(pending.target, target);
    assert_eq!(pending.source, source);
    assert_ne!(pending.candidate.id, candidate.id);
    assert_ne!(pending.candidate.id, source.id);
    let candidate = pending.candidate.clone();
    assert_eq!(pending.registry, registry);
    assert_eq!(
        pending.scope,
        Some(crate::workspace_model::views::Scope::Channel(channel))
    );
    assert!(pending.writer.ptr_eq(&writer));
    assert_ne!(pending.attempt, first_attempt);
    let retry_attempt = pending.attempt;
    assert_eq!(runtime(&app, card).session, source);
    assert_eq!(
        runtime(&app, card).composer.text(),
        "First prompt remains local"
    );
    assert_eq!(runtime(&app, card).attachments, images);
    drop(app.draft_start_checkpointed(first_target, first_attempt, first_result));
    no_starter(&app, card);
    assert_eq!(app.chat_ui.draft_checkpoints[&card].attempt, retry_attempt);

    let (retry_target, received_attempt, result) = checkpoint(retry);
    assert_eq!(retry_target, target);
    assert_eq!(received_attempt, retry_attempt);
    assert!(
        result.is_ok(),
        "the repaired writer must accept this exact retry: {result:?}"
    );
    assert_eq!(stored(&app, card), candidate);
    let saved = store.load_workspace(app.durable.id, None).unwrap().unwrap();
    assert_eq!(saved.chat_drafts[&card], "First prompt remains local");
    assert_eq!(saved.chat_draft_attachments[&card], images);
    // Even this real successful receipt carries no authority for the old
    // nonce. Only the current retry can transition the original draft.
    drop(app.draft_start_checkpointed(first_target, first_attempt, result.clone()));
    no_starter(&app, card);
    let start = app.draft_start_checkpointed(retry_target, retry_attempt, result.clone());
    let started = app
        .chat_ui
        .attempt(card)
        .expect("one authorized start")
        .target;
    assert!(
        matches!(app.chat_ui.phases.get(&card), Some(Phase::Starting(attempt))
        if attempt.target == started && attempt.session == candidate)
    );
    assert_eq!(
        runtime(&app, card)
            .queued
            .as_ref()
            .unwrap()
            .prompt
            .source
            .text(),
        "First prompt remains local"
    );
    assert_eq!(
        runtime(&app, card)
            .queued
            .as_ref()
            .unwrap()
            .prompt
            .attachments,
        images
    );
    drop(app.draft_start_checkpointed(retry_target, retry_attempt, result.clone()));
    drop(app.draft_start_checkpointed(first_target, first_attempt, result));
    assert_eq!(app.chat_ui.attempt(card).unwrap().target, started);
    assert_eq!(
        runtime(&app, card)
            .queued
            .as_ref()
            .unwrap()
            .prompt
            .source
            .text(),
        "First prompt remains local"
    );
    assert_eq!(
        runtime(&app, card)
            .queued
            .as_ref()
            .unwrap()
            .prompt
            .attachments,
        images
    );
    drop(start);
}

#[test]
fn failed_first_start_checkpoint_restores_only_the_current_unclaimed_composer() {
    for context in [
        "current",
        "other-control",
        "other-card",
        "other-window",
        "modal",
        "stale",
        "registry",
        "writer",
        "scope",
        "runtime-replaced",
        "source-replaced",
        "identity-replaced",
        "replacement-both",
    ] {
        let (mut app, _directory, card, target) = fixture();
        app.refresh_ui.focused = true;
        app.workspace.resize_viewport(1200.0);
        let _ = app.workspace.take_widget_focus_request();
        let source = runtime(&app, card).session.clone();
        let mut foreign = source.clone();
        foreign.id = TerminalId::new();
        app.session
            .as_ref()
            .unwrap()
            .operation_store()
            .replace_chat_identity(card, source.id, &foreign)
            .unwrap();
        let save = app.start_chat_draft(target);
        let (target, attempt, result) = checkpoint(save);
        assert!(result.is_err(), "actual writer refusal: {context}");
        match context {
            "other-control" => {
                app.sidebar_model.projects.push(SidebarProject::new(
                    ProjectId::new(),
                    RepositoryId::new(),
                    "Search fixture".into(),
                    PathBuf::from("/synthetic/project/.git"),
                    Vec::new(),
                    Vec::new(),
                ));
                app.sidebar_state.apply(&SidebarAction::ToggleControls);
            }
            "other-card" => {
                let other = app.workspace.order().find(|id| *id != card).unwrap();
                app.workspace.focus(other).unwrap();
                let _ = app.workspace.take_widget_focus_request();
            }
            "other-window" => app.refresh_ui.focused = false,
            "modal" => app.settings_ui.reset_confirm = true,
            "registry" => app.workspace_model.identity = uuid::Uuid::new_v4(),
            "writer" => app.session = None,
            "scope" => {
                Arc::make_mut(&mut app.durable)
                    .channels
                    .push(crate::model::ProjectChannel {
                        id: crate::model::ChannelId::new(),
                        project_id: ProjectId::new(),
                        title: "Moved scope".into(),
                        title_source: Default::default(),
                        ordinal: 1,
                        shared: false,
                        cards: vec![card],
                        focused: Some(card),
                        checkout: None,
                    });
            }
            "runtime-replaced" => {
                let newer = app.chat_ui.next_target(card);
                match app.cards.get_mut(&card).unwrap() {
                    CardRuntime::Chat(runtime) => runtime.retarget(newer),
                    _ => unreachable!(),
                }
            }
            "source-replaced" => {
                let CardKind::Chat(source) = &mut app.card_state_mut(card).unwrap().kind else {
                    unreachable!()
                };
                source.launch.recipe.arguments.push("changed source".into());
            }
            "identity-replaced" => {
                let CardKind::Chat(source) = &mut app.card_state_mut(card).unwrap().kind else {
                    unreachable!()
                };
                source.id = TerminalId::new();
            }
            "replacement-both" => {
                let mut replacement = source.clone();
                replacement.id = TerminalId::new();
                app.card_state_mut(card).unwrap().kind = CardKind::Chat(replacement.clone());
                match app.cards.get_mut(&card).unwrap() {
                    CardRuntime::Chat(runtime) => runtime.session = replacement,
                    _ => unreachable!(),
                }
            }
            "stale" => {
                app.chat_ui
                    .draft_checkpoints
                    .get_mut(&card)
                    .unwrap()
                    .attempt = uuid::Uuid::new_v4();
            }
            _ => {}
        }
        // The same draft with another window's options is still this composer's
        // draft: it adopts them and keeps the keyboard. A different conversation
        // in the card is not, so its reader keeps both.
        let retained_source = match (context, &app.card_state(card).unwrap().kind) {
            ("source-replaced", CardKind::Chat(source)) => source.clone(),
            _ => runtime(&app, card).session.clone(),
        };
        let recovery = app.draft_start_checkpointed(target, attempt, result);
        let chosen = (context == "other-control").then(sidebar::search_focus_id);
        let task = chosen.as_ref().map_or_else(Task::none, |id| {
            iced::widget::operation::focus(id.clone()).map(cosmic::Action::App)
        });
        let expected = if matches!(
            context,
            "current" | "registry" | "writer" | "scope" | "source-replaced"
        ) {
            Some(card_control_id(card, "chat-composer"))
        } else {
            chosen
        };
        assert_eq!(
            crate::app::tests::focused(&app, task.chain(recovery)),
            expected,
            "{context}: execute the actual recovery task on the rendered widget tree"
        );
        no_starter(&app, card);
        assert_eq!(runtime(&app, card).session, retained_source);
        assert_eq!(
            runtime(&app, card).composer.text(),
            "First prompt remains local"
        );
    }
}

#[test]
fn changed_draft_or_source_and_stale_checkpoint_cannot_authorize_first_start() {
    for change in [
        "edit",
        "edit-back",
        "source",
        "account",
        "scope",
        "backend",
        "registry",
        "target",
        "closed",
        "writer",
        "nonce",
    ] {
        let (mut app, _directory, card, target) = fixture();
        let task = app.start_chat_draft(target);
        let candidate = app.chat_ui.draft_checkpoints[&card].candidate.id;
        let (target, attempt, result) = checkpoint(task);
        assert!(result.is_ok());
        match change {
            "edit" | "edit-back" => {
                let runtime = match app.cards.get_mut(&card).unwrap() {
                    CardRuntime::Chat(r) => r,
                    _ => unreachable!(),
                };
                runtime.replace_draft(text_editor::Content::with_text("Edited while saving"));
                if change == "edit-back" {
                    runtime.replace_draft(text_editor::Content::with_text(
                        "First prompt remains local",
                    ));
                }
            }
            "source" => {
                let CardKind::Chat(source) = &mut app.card_state_mut(card).unwrap().kind else {
                    unreachable!()
                };
                source
                    .launch
                    .recipe
                    .arguments
                    .push("different source".into());
            }
            "account" => {
                let CardKind::Chat(source) = &mut app.card_state_mut(card).unwrap().kind else {
                    unreachable!()
                };
                source
                    .launch
                    .recipe
                    .environment
                    .insert("TEST_ACCOUNT".into(), "different original account".into());
            }
            "scope" => {
                Arc::make_mut(&mut app.durable)
                    .channels
                    .push(crate::model::ProjectChannel {
                        id: crate::model::ChannelId::new(),
                        project_id: crate::model::ProjectId::new(),
                        title: "Moved scope".into(),
                        title_source: Default::default(),
                        ordinal: 1,
                        shared: false,
                        cards: vec![card],
                        focused: Some(card),
                        checkout: None,
                    });
            }
            "backend" => {
                app.chat_ui
                    .draft_checkpoints
                    .get_mut(&card)
                    .unwrap()
                    .backend = Some((
                    "old device".into(),
                    "old host".into(),
                    "old transport".into(),
                ))
            }
            "registry" => app.workspace_model.identity = uuid::Uuid::new_v4(),
            "target" => {
                let newer = app.chat_ui.next_target(card);
                match app.cards.get_mut(&card).unwrap() {
                    CardRuntime::Chat(r) => r.retarget(newer),
                    _ => unreachable!(),
                }
            }
            "closed" => app.chat_discard(card),
            "writer" => app.session = None,
            "nonce" => {
                app.chat_ui
                    .draft_checkpoints
                    .get_mut(&card)
                    .unwrap()
                    .attempt = uuid::Uuid::new_v4()
            }
            _ => unreachable!(),
        }
        drop(app.draft_start_checkpointed(target, attempt, result));
        assert!(
            !matches!(app.chat_ui.phases.get(&card), Some(Phase::Starting(_))),
            "{change}"
        );
        assert!(
            app.chat_ui.abandoned.is_empty(),
            "{change}: never-started B must not be retired"
        );
        if app.cards.contains_key(&card) {
            assert!(runtime(&app, card).handle().is_none());
            assert!(runtime(&app, card).queued.is_none());
        }
        if change != "nonce" {
            assert!(app.chat_ui.draft_checkpoints.is_empty());
        }
        if !matches!(change, "nonce" | "closed" | "writer") {
            // B landed, but nothing started: storage returns to the
            // conversation the composer shows, so later saves are accepted.
            app.session
                .as_ref()
                .unwrap()
                .flush(Duration::from_secs(5))
                .unwrap();
            let shown = match &app.card_state(card).unwrap().kind {
                CardKind::Chat(source) => source.clone(),
                _ => unreachable!(),
            };
            assert_eq!(stored(&app, card), shown, "{change}");
            assert_ne!(shown.id, candidate, "{change}");
            app.persist();
            app.session
                .as_ref()
                .unwrap()
                .flush(Duration::from_secs(5))
                .unwrap();
        } else if change == "nonce" {
            assert_eq!(
                app.chat_ui.draft_checkpoints[&card].candidate.id, candidate,
                "no new candidate or false rollback"
            );
        }
    }
}

#[test]
fn options_another_window_chose_during_the_first_save_leave_the_draft_sendable() {
    let (mut app, _directory, card, target) = fixture();
    let task = app.start_chat_draft(target);
    let (target, attempt, result) = checkpoint(task);
    assert!(result.is_ok());
    // The shared projection installs the peer's recipe on the card; the draft
    // keeps its launch while its first save is in flight.
    let CardKind::Chat(chosen) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    chosen
        .launch
        .recipe
        .arguments
        .push("chosen in another window".into());
    let chosen = chosen.clone();
    drop(app.adopt_shared_draft_session(card, &chosen));
    assert_ne!(runtime(&app, card).session, chosen);

    drop(app.draft_start_checkpointed(target, attempt, result));
    no_starter(&app, card);
    assert_eq!(runtime(&app, card).session, chosen);
    assert_eq!(
        runtime(&app, card).composer.text(),
        "First prompt remains local"
    );
    assert!(
        runtime(&app, card)
            .error
            .as_deref()
            .is_some_and(|error| error.contains("changed in another window")),
        "a Send that started nothing must say why"
    );
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    assert_eq!(stored(&app, card), chosen);

    // Send works again, and starts on the options the other window chose.
    let retry = app.start_chat_draft(target);
    let (target, attempt, result) = checkpoint(retry);
    assert!(result.is_ok());
    drop(app.draft_start_checkpointed(target, attempt, result));
    let attempted = app
        .chat_ui
        .attempt(card)
        .expect("retry starts")
        .session
        .clone();
    assert_eq!(attempted.launch.recipe, chosen.launch.recipe);
    assert_ne!(attempted.id, chosen.id);
}

/// A model and effort another window chose for the draft are what its first
/// message starts on here, and the started chat carries no draft choice: it
/// names its model in the start, and a launch's identity outlives the draft.
#[test]
fn a_model_another_window_chose_starts_the_draft_and_leaves_its_launch() {
    let (mut app, _directory, card, target) = fixture();
    let CardKind::Chat(chosen) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    chosen.launch.draft_model = Some(Box::new(crate::model::ChatDraftModel {
        session: chosen.id,
        provider: chosen.launch.provider,
        model: Some("chosen-elsewhere".into()),
        reasoning: Some("high".into()),
    }));
    let chosen = chosen.clone();
    drop(app.adopt_shared_draft_session(card, &chosen));
    assert_eq!(runtime(&app, card).session, chosen);

    let task = app.start_chat_draft(target);
    let pending = &app.chat_ui.draft_checkpoints[&card];
    assert_eq!(
        pending.model,
        Some(("chosen-elsewhere".into(), Some("high".into())))
    );
    assert_eq!(pending.candidate.launch.draft_model, None);
    let (target, attempt, result) = checkpoint(task);
    assert!(result.is_ok());
    drop(app.draft_start_checkpointed(target, attempt, result));
    let attempted = app
        .chat_ui
        .attempt(card)
        .expect("the draft starts")
        .session
        .clone();
    assert_eq!(attempted.launch.draft_model, None);
    assert_eq!(
        chat::Launch {
            draft_model: None,
            ..chosen.launch.clone()
        },
        attempted.launch
    );
}

#[test]
fn edited_message_requires_a_new_save_before_starting() {
    let (mut app, _directory, card, target) = fixture();
    let first = app.start_chat_draft(target);
    let candidate = app.chat_ui.draft_checkpoints[&card].candidate.id;
    let (target, old_attempt, result) = checkpoint(first);
    match app.cards.get_mut(&card).unwrap() {
        CardRuntime::Chat(runtime) => {
            runtime.replace_draft(text_editor::Content::with_text("Second deliberate send"))
        }
        _ => unreachable!(),
    }
    drop(app.draft_start_checkpointed(target, old_attempt, result));
    no_starter(&app, card);
    let next = app.start_chat_draft(target);
    let candidate = {
        let retry = app.chat_ui.draft_checkpoints[&card].candidate.id;
        assert_ne!(retry, candidate, "the declined B was returned to A");
        retry
    };
    let attempt = app.chat_ui.draft_checkpoints[&card].attempt;
    assert_ne!(attempt, old_attempt);
    drop(app.draft_start_checkpointed(target, old_attempt, Ok(())));
    no_starter(&app, card);
    let (target, attempt, result) = checkpoint(next);
    assert!(result.is_ok());
    let restored = app
        .session
        .as_ref()
        .unwrap()
        .operation_store()
        .load_workspace(app.durable.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(restored.chat_drafts[&card], "Second deliberate send");
    let start = app.draft_start_checkpointed(target, attempt, result);
    assert_eq!(
        runtime(&app, card)
            .queued
            .as_ref()
            .unwrap()
            .prompt
            .source
            .text(),
        "Second deliberate send"
    );
    assert!(
        matches!(app.chat_ui.phases.get(&card), Some(Phase::Starting(a)) if a.session.id == candidate)
    );
    drop(start);
}

#[test]
fn closing_a_checkpoint_keeps_landed_identity_tombstoned_without_an_actor_or_prompt_leak() {
    let (mut app, _directory, card, target) = fixture();
    let task = app.start_chat_draft(target);
    let candidate = app.chat_ui.draft_checkpoints[&card].candidate.clone();
    // Closing is allowed before this result is delivered, even if storage B
    // has landed. The later completion has no authority to reopen or start.
    app.card_state_mut(card).unwrap().existence = crate::model::Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("closed during first save".into()),
        },
    };
    app.chat_discard(card);
    app.cards.remove(&card);
    app.persist();
    assert!(app.chat_ui.draft_checkpoints.is_empty());
    assert!(!app.chat_ui.drafts.contains_key(&card));
    assert!(!app.chat_ui.draft_attachments.contains_key(&card));
    let (target, attempt, result) = checkpoint(task);
    assert!(result.is_ok(), "{result:?}");
    drop(app.draft_start_checkpointed(target, attempt, result));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let store = app.session.as_ref().unwrap().operation_store();
    let closed = store.load_card(card, None).unwrap().unwrap();
    assert!(!closed.existence.is_open());
    assert!(matches!(&closed.kind, CardKind::Chat(session) if session == &candidate));
    let restored = store.load_workspace(app.durable.id, None).unwrap().unwrap();
    assert!(!restored.chat_drafts.contains_key(&card));
    assert!(!restored.chat_draft_attachments.contains_key(&card));
    assert!(app.chat_ui.abandoned.is_empty());
    assert!(app.chat_ui.retiring.is_empty());
    assert!(!app.chat_ui.phases.contains_key(&card));
}

#[test]
fn deliberate_retry_does_not_rearm_an_unrelated_refused_identity() {
    let (mut app, _directory, card, target) = fixture();
    let source = runtime(&app, card).session.clone();
    let first = app.start_chat_draft(target);
    let candidate = app.chat_ui.draft_checkpoints[&card].candidate.clone();
    let (target, attempt, result) = checkpoint(first);
    assert!(result.is_ok());
    // Editing after the receipt declines activation and returns the
    // already-landed B to A behind it.
    match app.cards.get_mut(&card).unwrap() {
        CardRuntime::Chat(runtime) => {
            runtime.replace_draft(text_editor::Content::with_text("Edited first prompt"))
        }
        _ => unreachable!(),
    }
    drop(app.draft_start_checkpointed(target, attempt, result));
    let mut unrelated = runtime(&app, card).session.clone();
    unrelated.id = TerminalId::new();
    drop(app.insert_chat_card(unrelated.clone(), None, None));
    let other = app.workspace.focused().unwrap();
    app.persist();
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let store = app.session.as_ref().unwrap().operation_store();
    let mut foreign = unrelated.clone();
    foreign.id = TerminalId::new();
    store
        .replace_chat_identity(other, unrelated.id, &foreign)
        .unwrap();
    let mut refused = unrelated.clone();
    refused.id = TerminalId::new();
    let snapshot = app.persistent_workspace();
    app.session.as_ref().unwrap().replace_chat_identity(
        other,
        unrelated.id,
        refused.clone(),
        snapshot,
    );
    assert!(
        app.session
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
            .is_err()
    );
    // Make the unrelated request eligible again in this isolated store. A
    // global retry_save would now replace it; this exact Send must not do so.
    store
        .replace_chat_identity(other, foreign.id, &unrelated)
        .unwrap();
    assert_eq!(stored(&app, card), source);
    let retry = app.start_chat_draft(target);
    let retried = app.chat_ui.draft_checkpoints[&card].candidate.clone();
    assert_ne!(retried.id, candidate.id);
    let (_target, _attempt, result) = checkpoint(retry);
    // The barrier answers for this pane's own writes only: another pane's
    // refused identity is that pane's problem, not a reason to keep this
    // conversation from starting.
    assert!(
        result.is_ok(),
        "an unrelated refusal must not fail this draft's checkpoint: {result:?}"
    );
    // This card's own C landed beside the unrelated refusal.
    assert_eq!(stored(&app, card), retried);
    // And this Send did not retry the window's refused writes on the way.
    assert_eq!(stored(&app, other), unrelated);
    assert_ne!(stored(&app, other), refused);
}

/// A first save that landed but whose answer never came - the receipt
/// timed out - starts nothing. Its identity goes back to the one the reader
/// still sees, so the composer keeps saving as they edit.
#[test]
fn a_first_save_whose_answer_timed_out_returns_its_identity_and_keeps_autosaving() {
    let (mut app, _directory, card, target) = fixture();
    let source = stored(&app, card);
    let task = app.start_chat_draft(target);
    let candidate = app.chat_ui.draft_checkpoints[&card].candidate.clone();
    let (target, attempt, result) = checkpoint(task);
    assert!(result.is_ok());
    assert_eq!(stored(&app, card), candidate, "the candidate landed");
    drop(app.draft_start_checkpointed(
        target,
        attempt,
        Err(crate::session::PaneSaveRefusal::Unsaved(
            "the save had not finished after 30 seconds. Send again to retry.".into(),
        )),
    ));
    no_starter(&app, card);
    assert_eq!(runtime(&app, card).session, source);
    assert_eq!(
        runtime(&app, card).composer.text(),
        "First prompt remains local"
    );
    // The failed receipt queued the return to the reader's identity.
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    assert_eq!(stored(&app, card), source);
    match app.cards.get_mut(&card).unwrap() {
        CardRuntime::Chat(runtime) => {
            runtime.replace_draft(text_editor::Content::with_text("Autosaved after failure"))
        }
        _ => unreachable!(),
    }
    app.persist();
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let saved = app
        .session
        .as_ref()
        .unwrap()
        .operation_store()
        .load_workspace(app.durable.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(saved.chat_drafts[&card], "Autosaved after failure");
}

#[test]
fn declined_first_start_leaves_a_provider_switch_its_expected_identity() {
    // A landed B whose start was declined must not strand storage on B: the
    // picker's provider switch replaces the identity the composer shows, A.
    let (mut app, directory, card, target) = fixture();
    let source = runtime(&app, card).session.clone();
    let task = app.start_chat_draft(target);
    let (target, attempt, result) = checkpoint(task);
    assert!(result.is_ok());
    app.settings_ui.reset_confirm = true;
    drop(app.draft_start_checkpointed(target, attempt, result));
    app.settings_ui.reset_confirm = false;
    no_starter(&app, card);
    let switched = fresh_chat_session(
        Provider::Claude,
        source.id,
        directory.path().to_owned(),
        &Account::system(Provider::Claude),
        false,
    )
    .unwrap();
    app.replace_chat_conversation(card, switched.clone());
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    assert_eq!(stored(&app, card), switched);
}

#[test]
fn old_writer_candidate_is_never_projected_into_a_replacement_store() {
    for forgotten in [false, true] {
        let (mut app, _directory, card, target) = fixture();
        let source = runtime(&app, card).session.clone();
        let task = app.start_chat_draft(target);
        let candidate = app.chat_ui.draft_checkpoints[&card].candidate.clone();
        let (target, attempt, result) = checkpoint(task);
        assert!(result.is_ok());
        let old_writer = app.session.take().unwrap();
        if forgotten {
            app.chat_forget(card);
            assert!(app.chat_ui.draft_checkpoints.is_empty());
        }
        let without_writer = app.persistent_workspace();
        assert!(
            matches!(&without_writer.cards.iter().find(|state| state.id == card).unwrap().kind,
            CardKind::Chat(session) if session == &source)
        );
        let replacement_directory = tempfile::tempdir().unwrap();
        let (replacement, _) = crate::session::SessionRuntime::open(
            replacement_directory.path().join("replacement.sqlite3"),
            crate::model::BootId::new("replacement-writer"),
        )
        .unwrap();
        app.session = Some(replacement);
        drop(app.draft_start_checkpointed(target, attempt, result));
        app.persist();
        app.session
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
            .unwrap();
        assert_eq!(stored(&app, card), source);
        let old = old_writer
            .operation_store()
            .load_card(card, None)
            .unwrap()
            .unwrap();
        assert!(matches!(&old.kind, CardKind::Chat(session) if session == &candidate));
        no_starter(&app, card);
    }
}

#[test]
fn saved_first_prompt_keeps_exact_whitespace_and_original_images_before_later_edits() {
    for later in ["independent later text\t  \n", " \t\n\n"] {
        let (mut app, directory, card, target) = fixture();
        let first = "  original first prompt\t \n\n";
        match app.cards.get_mut(&card).unwrap() {
            CardRuntime::Chat(runtime) => {
                runtime.replace_draft(text_editor::Content::with_text(first))
            }
            _ => unreachable!(),
        }
        let original_image = runtime(&app, card).attachments[0].clone();
        let save = app.start_chat_draft(target);
        let (target, attempt, result) = checkpoint(save);
        assert!(result.is_ok());
        let starter = app.draft_start_checkpointed(target, attempt, result);

        let later_image = Attachment {
            path: directory.path().join("later-image.png"),
            reference: Some(chat::ImageReference {
                id: uuid::Uuid::new_v4(),
                number: 2,
                device: uuid::Uuid::new_v4(),
                name: "later-image.png".into(),
                sha256: "b".repeat(64),
                extension: "png".into(),
            }),
        };
        match app.cards.get_mut(&card).unwrap() {
            CardRuntime::Chat(runtime) => {
                runtime.replace_draft(text_editor::Content::with_text(later));
                runtime.attachments.push(later_image.clone());
                runtime.attachments.push(original_image.clone());
            }
            _ => unreachable!(),
        }
        assert_eq!(
            runtime(&app, card)
                .queued
                .as_ref()
                .unwrap()
                .prompt
                .source
                .text(),
            first
        );
        assert_eq!(runtime(&app, card).composer.text(), later);
        app.persist();
        app.session
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
            .unwrap();
        let store = app.session.as_ref().unwrap().operation_store();
        let restored = store.load_workspace(app.durable.id, None).unwrap().unwrap();
        assert_eq!(restored.chat_drafts[&card], format!("{first}\n{later}"));
        assert_eq!(
            restored.chat_draft_attachments[&card],
            vec![original_image, later_image]
        );
        // Loading this field is recovery data, not a provider submission, and
        // preparing the snapshot has not changed either independent source.
        assert_eq!(
            runtime(&app, card)
                .queued
                .as_ref()
                .unwrap()
                .prompt
                .source
                .text(),
            first
        );
        assert_eq!(runtime(&app, card).composer.text(), later);
        drop(starter);
        let started = app.chat_ui.attempt(card).unwrap().target;
        drop(app.handle_chat_ui(Action::Ready(
            started,
            Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
                "fixture refused before accepting a user item",
            )))))),
        )));
        assert_eq!(
            runtime(&app, card).composer.text(),
            format!("{first}\n{later}")
        );
        assert_eq!(
            runtime(&app, card).attachments,
            restored.chat_draft_attachments[&card]
        );
        app.persist();
        app.session
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
            .unwrap();
        let failed = store.load_workspace(app.durable.id, None).unwrap().unwrap();
        assert_eq!(failed.chat_drafts[&card], format!("{first}\n{later}"));
        assert_eq!(
            failed.chat_draft_attachments[&card],
            restored.chat_draft_attachments[&card]
        );
    }
}
/// Reducer/real-writer regression only. The fixture supplies Ready and the
/// provider receipt; provider futures are never polled. Native Claude is a
/// separate acceptance requirement.
#[test]
fn accepted_first_prompt_keeps_default_channel_pane_across_empty_reads() {
    // Fresh Claude emits Ready before a native Session frame. Keep the original
    // already-confirmed case, and also clear the first command while identity
    // is still absent: neither an ID nor a pending command protects that pane.
    for (late_native_identity, wake_before_ack, refuse_creation, disconnect_before_refusal) in [
        (false, true, false, false),
        (false, false, false, false),
        (true, true, false, false),
        (true, false, false, false),
        (false, true, true, false),
        (false, false, true, false),
        (true, true, true, false),
        (true, false, true, false),
        (false, true, true, true),
        (false, false, true, true),
        (true, true, true, true),
        (true, false, true, true),
    ] {
        use crate::app::workspace_model_sync::ModelUpdate;
        use crate::workspace_model::{
            ModelChannel,
            views::{Change, Scope},
        };
        let mut app = crate::app::tests::context_inspector_test_app(false);
        // Model the mounted foreground strip; a zero-width fixture intentionally
        // drops transcript bodies as offscreen presentation.
        app.workspace.resize_viewport(1280.0);
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().to_path_buf();
        let project = crate::model::ProjectId::new();
        app.sidebar_model
            .projects
            .push(crate::sidebar::SidebarProject::new(
                project,
                crate::repository::RepositoryId::new(),
                "First send".into(),
                repository.clone(),
                vec![],
                vec![],
            ));
        let channel = crate::model::ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                id: channel,
                project_id: project,
                title: String::new(),
                title_source: Default::default(),
                ordinal: 1,
                shared: true,
                cards: vec![],
                focused: None,
                checkout: None,
            });
        Arc::make_mut(&mut app.durable).active_channel = Some(channel);
        app.active_workspace = Some(repository.clone());
        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.workspace_model.sequence = 1;
        app.workspace_model.channels.push(ModelChannel {
            id: channel,
            repository: repository.clone(),
            title: String::new(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        });
        app.workspace_model.views.push(View {
            revision: 1,
            ..View::empty(channel)
        });
        let scope = Scope::Channel(channel);
        app.acknowledge_view_edit(scope.clone(), None);
        let (sender, published) = test_model_channel();
        app.workspace_model_tx = sender;
        let (writer, _) = crate::session::SessionRuntime::open(
            directory.path().join("state.sqlite3"),
            crate::model::BootId::new("first-acceptance-view"),
        )
        .unwrap();
        app.session = Some(writer);
        drop(app.new_native_chat_with_lifetime(Provider::Claude, Some(repository), true));
        let card = app.workspace.focused().unwrap();
        let target = runtime(&app, card).target;
        assert!(app.chat_is_unused_default(card));
        let empty = app.workspace_model.clone();
        drop(app.handle_chat_ui(Action::Composer(
            target,
            text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
                "one original prompt".into(),
            ))),
        )));
        drop(app.apply_workspace_model_update(ModelUpdate::Read(empty.clone())));
        let save = app.handle_chat_ui(Action::Submit(target, PromptMode::Send));
        drop(app.apply_workspace_model_update(ModelUpdate::Read(empty.clone())));
        let (target, attempt, result) = checkpoint(save);
        assert!(result.is_ok());
        drop(app.handle_chat_ui(Action::DraftStartCheckpointed(target, attempt, result)));
        let actor = app.chat_ui.attempt(card).unwrap().session.id;
        let ready = super::ready_message_for_pending_switch(
            &app,
            card,
            Snapshot {
                ready: true,
                session_id: (!late_native_identity).then(|| "first-send-native-thread".into()),
                ..Snapshot::default()
            },
        );
        drop(app.update(ready));
        let target = runtime(&app, card).target;
        let handle = runtime(&app, card).handle().unwrap().clone();
        let pending = runtime(&app, card).commands.in_flight().unwrap();
        assert_eq!(pending.queued, Some(QueuedStep::Prompt));
        assert_eq!(pending.sent.as_deref(), Some("one original prompt"));
        let command = pending.id;
        drop(app.apply_workspace_model_update(ModelUpdate::Read(empty.clone())));
        assert_eq!(
            runtime(&app, card).commands.in_flight().unwrap().id,
            command
        );
        let accepted_snapshot = Snapshot {
            ready: true,
            busy: true,
            session_id: Some("first-send-native-thread".into()),
            items: vec![Arc::new(chat::Item {
                id: "original-user-item".into(),
                role: chat::Role::User,
                content: chat::ItemContent::Text {
                    text: "one original prompt".into(),
                    thinking: false,
                    phase: Default::default(),
                },
                started_at: None,
                at: None,
            })],
            ..Snapshot::default()
        };
        super::show_chat_snapshot_for_test(
            &mut app,
            card,
            if late_native_identity {
                Snapshot {
                    ready: true,
                    busy: true,
                    ..Snapshot::default()
                }
            } else {
                accepted_snapshot.clone()
            },
        );
        if wake_before_ack {
            drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Changed))));
        }
        drop(app.handle_chat_ui(Action::CommandFinished(target, command, Ok(()))));
        if !wake_before_ack {
            drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Changed))));
        }
        assert!(runtime(&app, card).commands.is_idle());
        assert!(runtime(&app, card).queued.is_none());
        assert!(!app.shared_chat_has_local_work(card));
        let mut edits = std::iter::from_fn(|| published.try_recv().ok()).collect::<Vec<_>>();
        if refuse_creation {
            if disconnect_before_refusal {
                drop(app.update(Message::ChatUi(Action::Wake(
                    target,
                    Wake::Disconnected("fixture reader connection lost after acceptance".into()),
                ))));
                assert!(runtime(&app, card).disconnected);
                assert!(!app.shared_chat_has_local_work(card));
            }
            let operation = edits
                .iter()
                .find_map(|edit| match edit {
                    ModelEdit::ChangeView {
                        operation,
                        change: Change::Insert { pane, .. },
                        ..
                    } if pane.id == card => Some(*operation),
                    _ => None,
                })
                .unwrap();
            // Unknown callbacks cannot retain a pane or consume its real intent.
            drop(app.apply_workspace_model_update(ModelUpdate::ViewRefused {
                scope: scope.clone(),
                operation: uuid::Uuid::new_v4(),
                error: "unrelated refused edit".into(),
            }));
            assert!(!app.durable.local_only_cards.contains(&card));
            drop(app.apply_workspace_model_update(ModelUpdate::ViewRefused {
                scope: Scope::Channel(crate::model::ChannelId::new()),
                operation,
                error: "same nonce in the wrong scope".into(),
            }));
            assert!(!app.durable.local_only_cards.contains(&card));
            assert!(Arc::ptr_eq(runtime(&app, card).handle().unwrap(), &handle));
            assert_eq!(runtime(&app, card).session.id, actor);
            drop(app.apply_workspace_model_update(ModelUpdate::ViewRefused {
                scope: scope.clone(),
                operation,
                error: "first publication refused after prompt acceptance".into(),
            }));
            assert!(app.durable.local_only_cards.contains(&card));
            assert!(
                runtime(&app, card)
                    .composer_note()
                    .unwrap()
                    .contains("could not be shared")
            );
            assert!(Arc::ptr_eq(runtime(&app, card).handle().unwrap(), &handle));
            assert_eq!(runtime(&app, card).session.id, actor);
            if disconnect_before_refusal {
                // The lost connection stays the conversation's state, which
                // its own Reconnect answers; the note speaks only of this
                // pane.
                assert!(
                    !runtime(&app, card)
                        .composer_note()
                        .unwrap()
                        .contains("Reconnect")
                );
                assert!(
                    runtime(&app, card)
                        .error
                        .as_deref()
                        .is_some_and(|error| error.contains("connection lost"))
                );
                assert_eq!(
                    app.chat_retry_intent(card, &runtime(&app, card).session),
                    chat::Intent::Restore
                );
            }
            assert!(!app.shared_chat_has_local_work(card));
        }
        if late_native_identity {
            assert!(runtime(&app, card).session.launch.session_id.is_none());
            drop(app.apply_workspace_model_update(ModelUpdate::Read(empty.clone())));
            let unconfirmed = runtime(&app, card);
            assert!(Arc::ptr_eq(unconfirmed.handle().unwrap(), &handle));
            assert_eq!(unconfirmed.session.id, actor);
            assert!(unconfirmed.session.launch.session_id.is_none());
            assert!(unconfirmed.commands.is_idle() && unconfirmed.queued.is_none());
            assert!(app.card_state(card).unwrap().existence.is_open());
            assert_eq!(app.workspace.focused(), Some(card));
            let saved = app.persistent_workspace();
            assert_eq!(saved.local_only_cards.contains(&card), refuse_creation);
            assert_eq!(
                saved
                    .channels
                    .iter()
                    .find(|entry| entry.id == channel)
                    .unwrap()
                    .cards,
                vec![card]
            );
            // Only the later first-turn fixture snapshot confirms native ID;
            // no second submission or replacement actor may be needed.
            super::show_chat_snapshot_for_test(&mut app, card, accepted_snapshot);
            drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Changed))));
        }
        // This is the second failure predicate: the first command no longer
        // protects the pane, and the provider is still busy with the original turn.
        drop(app.apply_workspace_model_update(ModelUpdate::Read(empty.clone())));
        drop(app.handle_chat_ui(Action::CommandFinished(target, command, Ok(()))));
        drop(app.apply_workspace_model_update(ModelUpdate::Read(empty.clone())));
        let current = runtime(&app, card);
        assert!(Arc::ptr_eq(current.handle().unwrap(), &handle));
        assert_eq!(current.session.id, actor);
        assert_eq!(
            current.session.launch.session_id.as_deref(),
            Some("first-send-native-thread")
        );
        assert!(current.snapshot.busy);
        assert_eq!(
            current
                .snapshot
                .items
                .iter()
                .filter(|item| item.role == chat::Role::User)
                .count(),
            1
        );
        assert!(current.commands.is_idle() && current.queued.is_none());
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert_eq!(app.workspace.focused(), Some(card));
        let saved = app.persistent_workspace();
        assert_eq!(saved.local_only_cards.contains(&card), refuse_creation);
        assert_eq!(
            saved
                .channels
                .iter()
                .find(|entry| entry.id == channel)
                .unwrap()
                .cards,
            vec![card]
        );
        edits.extend(std::iter::from_fn(|| published.try_recv().ok()));
        assert_eq!(edits.iter().filter(|edit| matches!(edit, ModelEdit::ChangeView { change: Change::Insert { pane, .. }, .. } if pane.id == card)).count(), 1);
        assert!(!edits.iter().any(|edit| matches!(edit, ModelEdit::ChangeView { change: Change::Remove { id }, .. } if *id == card)));
        let mut accepted = app.workspace_model.clone();
        if refuse_creation {
            // UI-only reconstruction carries the exact saved local source;
            // it may neither republish the refusal nor lose the live reader.
            app.shared_views = crate::app::shared_views::State::for_workspace(&saved);
            app.acknowledge_view_edit(scope.clone(), None);
            for _ in 0..3 {
                drop(
                    app.apply_workspace_model_update(ModelUpdate::Read(
                        app.workspace_model.clone(),
                    )),
                );
                assert!(Arc::ptr_eq(runtime(&app, card).handle().unwrap(), &handle));
                assert_eq!(runtime(&app, card).session.id, actor);
                assert!(app.card_state(card).unwrap().existence.is_open());
                assert_eq!(app.workspace.focused(), Some(card));
            }
        }
        if !refuse_creation {
            for edit in edits {
                let ModelEdit::ChangeView { scope, change, .. } = &edit else {
                    continue;
                };
                let view = accepted
                    .views
                    .iter_mut()
                    .find(|view| view.scope == *scope)
                    .unwrap();
                let before = view.revision;
                let mut effects = EditEffects::default();
                if view.apply(change).unwrap() {
                    accepted.sequence += 1;
                    view.revision += 1;
                    effects.views.push(ViewRevision {
                        scope: scope.clone(),
                        before: Some(before),
                        after: Some(view.revision),
                    });
                }
                let receipt = test_server::published(
                    edit.into(),
                    EditReceipt {
                        identity: accepted.identity,
                        sequence: accepted.sequence,
                        effects,
                    },
                    vec![view.clone()],
                );
                drop(app.apply_workspace_model_update(receipt));
            }
        }
        app.session
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
            .unwrap();
        assert_eq!(stored(&app, card).id, actor);
        assert_eq!(
            stored(&app, card).launch.session_id.as_deref(),
            Some("first-send-native-thread")
        );
        assert!(
            !std::iter::from_fn(|| published.try_recv().ok()).any(|edit| matches!(edit,
        ModelEdit::ChangeView { change: Change::Insert { pane, .. }, .. } if pane.id == card))
        );
        assert!(!app.chat_start_pending(card));
        // The first turn finishes, so no local work protects the pane any
        // more. Later reads, including a reordered one from before the ack,
        // must neither detach it nor turn a shared creation local-only.
        let items = runtime(&app, card).snapshot.items.clone();
        super::show_chat_snapshot_for_test(
            &mut app,
            card,
            Snapshot {
                ready: true,
                busy: false,
                session_id: Some("first-send-native-thread".into()),
                items,
                ..Snapshot::default()
            },
        );
        drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Changed))));
        assert!(!runtime(&app, card).snapshot.busy);
        assert!(!app.shared_chat_has_local_work(card));
        let reads = if refuse_creation {
            vec![app.workspace_model.clone(), empty]
        } else {
            vec![accepted.clone(), empty, accepted]
        };
        for read in reads {
            drop(app.apply_workspace_model_update(ModelUpdate::Read(read)));
            assert!(Arc::ptr_eq(runtime(&app, card).handle().unwrap(), &handle));
            assert_eq!(runtime(&app, card).session.id, actor);
            assert!(app.card_state(card).unwrap().existence.is_open());
            assert_eq!(app.workspace.focused(), Some(card));
            assert_eq!(
                app.durable.local_only_cards.contains(&card),
                refuse_creation
            );
            assert_eq!(
                app.durable
                    .channels
                    .iter()
                    .find(|entry| entry.id == channel)
                    .unwrap()
                    .cards,
                vec![card]
            );
        }
        assert!(
            !std::iter::from_fn(|| published.try_recv().ok()).any(|edit| matches!(edit,
        ModelEdit::ChangeView { change: Change::Remove { id }, .. } if id == card))
        );
        if refuse_creation {
            // A separate app reads the actual saved workspace. This exercises
            // only projection/custody; native actor reattachment is not polled.
            let loaded = app
                .session
                .as_ref()
                .unwrap()
                .operation_store()
                .load_workspace(saved.id, None)
                .unwrap()
                .unwrap();
            let mut reopened = crate::app::tests::context_inspector_test_app(false);
            reopened.durable = Arc::new(loaded);
            reopened.sidebar_model.projects = app.sidebar_model.projects.clone();
            reopened.active_workspace = app.active_workspace.clone();
            reopened.workspace_model = app.workspace_model.clone().into();
            reopened.shared_views =
                crate::app::shared_views::State::for_workspace(&reopened.durable);
            reopened.acknowledge_view_edit(scope.clone(), None);
            for _ in 0..3 {
                drop(
                    reopened.apply_workspace_model_update(ModelUpdate::Read(
                        app.workspace_model.clone(),
                    )),
                );
                let state = reopened.card_state(card).unwrap();
                assert!(state.existence.is_open());
                assert!(matches!(&state.kind, CardKind::Chat(session) if session.id == actor));
                assert!(reopened.durable.local_only_cards.contains(&card));
                assert_eq!(
                    reopened
                        .durable
                        .channels
                        .iter()
                        .find(|entry| entry.id == channel)
                        .unwrap()
                        .cards,
                    vec![card]
                );
            }
            assert!(!reopened.chat_start_pending(card));
            // Retaining a refused creation grants no authority to override a
            // later canonical retirement.
            let mut retired = app.workspace_model.clone();
            retired.sequence += 1;
            retired.views[0].retired.push(card);
            drop(app.apply_workspace_model_update(ModelUpdate::Read(retired)));
            assert!(!app.cards.contains_key(&card));
            assert!(!app.card_state(card).unwrap().existence.is_open());
        }
    }
}

#[test]
fn draft_source_is_fixed_while_its_first_save_is_in_flight() {
    // A switch keeps A's id, so a declined B -> A return queued behind it
    // would replace the switch before it lands. The draft waits instead.
    let (mut app, _directory, card, target) = fixture();
    let source = runtime(&app, card).session.clone();
    let task = app.start_chat_draft(target);
    drop(app.handle_chat_ui(Action::DraftModel(target, Provider::Claude, None)));
    drop(app.handle_chat_ui(Action::ChooseAccount(
        target,
        Account::system(Provider::Codex).id(),
    )));
    assert_eq!(runtime(&app, card).session, source);
    assert!(matches!(&app.card_state(card).unwrap().kind, CardKind::Chat(s) if s == &source));
    let (target, attempt, result) = checkpoint(task);
    assert!(result.is_ok());
    app.settings_ui.reset_confirm = true;
    drop(app.draft_start_checkpointed(target, attempt, result));
    app.settings_ui.reset_confirm = false;
    app.persist();
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    assert_eq!(stored(&app, card), source);
    // Once the receipt answered, the same switch applies and saves.
    drop(app.handle_chat_ui(Action::DraftModel(target, Provider::Claude, None)));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let switched = stored(&app, card);
    assert_eq!(switched.id, source.id);
    assert_eq!(switched.launch.provider, Provider::Claude);
}

/// The production reader receives the Prompt Accepted response before the
/// later ChatRead response. Its command Task and wake subscription are
/// independent UI producers: a real, successful completion can remain queued
/// while the UI reduces EOF's Disconnected wake first. Both parents drain the
/// real wake FIFO; no command completion or wake is fabricated.
fn accepted_first_prompt_transport_disconnect_case(completion_first: bool, publish_user: bool) {
    let budget = Duration::from_secs(20);
    let deadline = std::time::Instant::now() + budget;
    let (finished, result) = std::sync::mpsc::channel();
    // The outer wait also bounds synchronous fixture setup and cleanup. Its
    // worker owns only temporary SQLite state and the private socket peer.
    std::thread::spawn(move || {
        let outcome = std::panic::catch_unwind(|| {
            accepted_first_prompt_transport_disconnect_before(
                completion_first,
                publish_user,
                deadline,
            );
        });
        let _ = finished.send(outcome);
    });
    match result.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
        Ok(Ok(())) => {}
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(error) => panic!("accepted-disconnect scenario exceeded its total 20s budget: {error}"),
    }
}

fn accepted_first_prompt_transport_disconnect_before(
    completion_first: bool,
    publish_user: bool,
    deadline: std::time::Instant,
) {
    use crate::terminal_ipc::{
        ClientEnvelope, ClientRequest, FrameCodec, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse,
    };
    use cosmic::iced::futures::StreamExt;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    const MAX_WAKES: usize = 64;
    const MAX_TASK_MESSAGES: usize = 64;
    const MAX_WIRE_MESSAGES: usize = 32;
    fn remaining(deadline: std::time::Instant) -> Duration {
        deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .expect("accepted-disconnect total scenario deadline expired")
    }

    let (mut app, _directory, card, draft_target) = fixture_for_provider(Provider::Claude);
    let _ = remaining(deadline);
    app.workspace.resize_viewport(1280.0);
    let original_text = runtime(&app, card).composer.text();
    let original_images = runtime(&app, card).attachments.clone();
    let save = app.handle_chat_ui(Action::Submit(draft_target, PromptMode::Send));
    let (target, attempt, result) = std::thread::spawn(move || {
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        executor.block_on(async move {
            let mut stream = cosmic::iced::runtime::task::into_stream(save).expect("save Task");
            for _ in 0..MAX_TASK_MESSAGES {
                let action = tokio::time::timeout(remaining(deadline), stream.next())
                    .await
                    .expect("checkpoint exceeded total scenario deadline")
                    .expect("save Task ended without its checkpoint receipt");
                if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(
                    Message::ChatUi(Action::DraftStartCheckpointed(target, attempt, result)),
                )) = action
                {
                    return (target, attempt, result);
                }
            }
            panic!("checkpoint exceeded {MAX_TASK_MESSAGES} task messages");
        })
    })
    .join()
    .unwrap();
    assert!(
        result.is_ok(),
        "the actual first-start checkpoint must settle"
    );
    // The provider-start Task is intentionally dropped. Only the private wire
    // peer below supplies the exact pending start's real client handshake.
    drop(app.handle_chat_ui(Action::DraftStartCheckpointed(target, attempt, result)));
    let attempt = app.chat_ui.attempt(card).unwrap();
    let target = attempt.target;
    let candidate = attempt.session.clone();
    let actor = candidate.id;
    let (client, mut server) = UnixStream::pair().unwrap();
    let (disconnect, disconnect_now) = mpsc::channel();
    let peer_text = original_text.clone();
    let peer_images = original_images.len();
    let peer = std::thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut codec = FrameCodec::new(crate::terminal_ipc::MAX_FRAME_BYTES);
        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("accepted-disconnect-host"),
            boot_id: crate::model::BootId::new("accepted-disconnect-boot"),
            host_incarnation: crate::model::HostIncarnation::new("accepted-disconnect-instance"),
        };
        let mut wire_messages = 0;
        let mut read = |codec: &mut FrameCodec, server: &mut UnixStream| -> ClientEnvelope {
            wire_messages += 1;
            assert!(
                wire_messages <= MAX_WIRE_MESSAGES,
                "private peer message count exceeded"
            );
            server
                .set_read_timeout(Some(remaining(deadline).min(Duration::from_secs(5))))
                .unwrap();
            codec.read(server).unwrap().unwrap()
        };
        let reply = |codec: &mut FrameCodec, server: &mut UnixStream, request_id, message| {
            server
                .set_write_timeout(Some(remaining(deadline).min(Duration::from_secs(5))))
                .unwrap();
            codec
                .write(
                    server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
        };
        let connect = read(&mut codec, &mut server);
        assert!(matches!(connect.request, ClientRequest::Connect { .. }));
        reply(
            &mut codec,
            &mut server,
            Some(connect.request_id),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: Vec::new(),
                },
            },
        );
        let start = read(&mut codec, &mut server);
        let ClientRequest::ChatStart { mut session, .. } = start.request else {
            panic!("the actual private handshake must request ChatStart");
        };
        assert_eq!(session.id, actor);
        assert_eq!(session.launch.provider, Provider::Claude);
        session.proof = Some(proof.clone());
        session.launch.session_id = Some("accepted-disconnect-native-thread".into());
        let initial = Snapshot {
            generation: 1,
            ready: true,
            session_id: session.launch.session_id.clone(),
            capabilities: chat::Capabilities {
                attachments: true,
                ..Default::default()
            },
            ..Snapshot::default()
        };
        reply(
            &mut codec,
            &mut server,
            Some(start.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: initial.clone(),
                },
            },
        );
        let mut prompt = None;
        let mut visible = false;
        while prompt.is_none() || !visible {
            let request = read(&mut codec, &mut server);
            match request.request {
                ClientRequest::ChatVisibility {
                    chat_id,
                    visible: next,
                } => {
                    assert_eq!(chat_id, actor);
                    visible = next;
                    reply(
                        &mut codec,
                        &mut server,
                        Some(request.request_id),
                        ServerMessage::Response {
                            response: ServerResponse::Accepted,
                        },
                    );
                }
                ClientRequest::ChatCommand {
                    chat_id,
                    command:
                        Command::Prompt {
                            text, attachments, ..
                        },
                }
                | ClientRequest::ChatDeliver {
                    chat_id,
                    command:
                        Command::Prompt {
                            text, attachments, ..
                        },
                    ..
                } => {
                    assert_eq!(chat_id, actor);
                    assert_eq!(text, peer_text);
                    assert_eq!(attachments.len(), peer_images);
                    assert!(
                        prompt.replace(request.request_id).is_none(),
                        "one first prompt"
                    );
                    // The host serves this socket serially. Queue this real
                    // receipt before answering any later ChatRead; only the
                    // UI driver may hold the resulting CommandFinished.
                    reply(
                        &mut codec,
                        &mut server,
                        Some(request.request_id),
                        ServerMessage::Response {
                            response: ServerResponse::Accepted,
                        },
                    );
                }
                other => panic!("unexpected request before first acceptance: {other:?}"),
            }
        }
        reply(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id: actor },
        );
        let read = loop {
            let request = read(&mut codec, &mut server);
            match request.request {
                ClientRequest::ChatRead { chat_id, .. } => {
                    assert_eq!(chat_id, actor);
                    break request.request_id;
                }
                ClientRequest::ChatVisibility {
                    chat_id,
                    visible: true,
                } => {
                    assert_eq!(chat_id, actor);
                    reply(
                        &mut codec,
                        &mut server,
                        Some(request.request_id),
                        ServerMessage::Response {
                            response: ServerResponse::Accepted,
                        },
                    );
                }
                other => panic!("expected the reader's real ChatRead, got {other:?}"),
            }
        };
        if publish_user {
            let accepted = Snapshot {
                generation: 2,
                busy: true,
                items: vec![Arc::new(chat::Item {
                    id: "accepted-disconnect-user-item".into(),
                    role: chat::Role::User,
                    content: chat::ItemContent::Text {
                        text: peer_text,
                        thinking: false,
                        phase: Default::default(),
                    },
                    started_at: None,
                    at: None,
                })],
                ..initial
            };
            reply(
                &mut codec,
                &mut server,
                Some(read),
                ServerMessage::Response {
                    response: ServerResponse::ChatSnapshot {
                        chat_id: actor,
                        snapshot: Some(accepted),
                    },
                },
            );
        }
        disconnect_now
            .recv_timeout(remaining(deadline).min(Duration::from_secs(5)))
            .unwrap();
        // Prompt Accepted was written before EOF. The User publication is
        // optional: the receipt alone must protect an accepted execution while
        // the UI driver holds the real successful command completion.
    });
    // Use the same State sender/receiver as the real wake subscription.
    let wake_sender = app.chat_ui.sender.clone();
    let wakes = app.chat_ui.receiver.clone();
    let mut wake_count = 0;
    let mut receive_wake = || {
        wake_count += 1;
        assert!(
            wake_count <= MAX_WAKES,
            "real wake FIFO exceeded {MAX_WAKES} messages"
        );
        let wait = remaining(deadline);
        let wakes = wakes.clone();
        std::thread::spawn(move || {
            let executor = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            executor.block_on(async move {
                tokio::time::timeout(wait, wakes.recv())
                    .await
                    .expect("the real wake queue must settle")
                    .unwrap()
            })
        })
        .join()
        .unwrap()
    };
    let handle = Arc::new(
        ClientHandle::fixture_start_on(client, candidate, move |wake| {
            let _ = wake_sender.try_send((target, wake));
        })
        .unwrap(),
    );
    let send = app.handle_chat_ui(Action::Ready(
        target,
        Ready(Arc::new(Mutex::new(Some(Ok(handle.clone()))))),
    ));
    // Present the foreground fixture through the Runtime's real visibility
    // policy. This fixture is not evidence of a mounted native window.
    if let CardRuntime::Chat(runtime) = app.cards.get_mut(&card).unwrap() {
        runtime.show(true);
    }
    assert!(handle.is_visible_for_test());
    let command = runtime(&app, card).commands.in_flight().unwrap();
    assert_eq!(command.queued, Some(QueuedStep::Prompt));
    let command_id = command.id;
    let retiring_before = app.chat_ui.retiring.clone();
    let completion = std::thread::spawn(move || {
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        executor.block_on(async move {
            let mut stream = cosmic::iced::runtime::task::into_stream(send).expect("prompt Task");
            for _ in 0..MAX_TASK_MESSAGES {
                let action = tokio::time::timeout(remaining(deadline), stream.next())
                    .await
                    .expect("command Task exceeded total scenario deadline")
                    .expect("prompt Task ended without CommandFinished");
                if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(
                    message @ Message::ChatUi(Action::CommandFinished(..)),
                )) = action
                {
                    return message;
                }
            }
            panic!("command Task exceeded {MAX_TASK_MESSAGES} messages without CommandFinished");
        })
    });
    if publish_user {
        // set_interest/show can enqueue Changed before the reader publishes the
        // accepted snapshot. Reduce the actual FIFO until the acceptance latch,
        // rather than assuming the first wake came from ChatSnapshot.
        loop {
            let (wake_target, wake) = receive_wake();
            assert_eq!(wake_target, target);
            assert!(
                matches!(&wake, Wake::Changed),
                "unexpected pre-acceptance wake: {wake:?}"
            );
            drop(app.handle_chat_ui(Action::Wake(wake_target, wake)));
            if handle.has_observed_user_item() {
                break;
            }
        }
        assert!(
            handle.has_observed_user_item(),
            "production reader latched accepted User item"
        );
    }
    // Collect and hold the actual successful callback before allowing EOF.
    // Delaying UI delivery does not delay a host reply or invent a frame order.
    let completed = completion.join().unwrap();
    assert!(
        matches!(&completed, Message::ChatUi(Action::CommandFinished(t, id, Ok(())))
        if *t == target && *id == command_id)
    );
    assert!(
        handle.has_accepted_user_input(),
        "authenticated acceptance is latched before UI completion delivery"
    );
    if !publish_user {
        assert!(
            !handle.has_observed_user_item(),
            "no User frame was sent by this peer"
        );
        assert!(
            handle
                .snapshot()
                .items
                .iter()
                .all(|item| item.role != chat::Role::User)
        );
    }
    disconnect.send(()).unwrap();
    let disconnected = loop {
        let (wake_target, wake) = receive_wake();
        assert_eq!(wake_target, target);
        match wake {
            changed @ Wake::Changed => {
                // The acceptance Changed may still be behind earlier local
                // wakes. Every Changed ahead of Disconnected is reduced.
                drop(app.handle_chat_ui(Action::Wake(wake_target, changed)));
            }
            disconnected @ Wake::Disconnected(_) => break disconnected,
            other => panic!("unexpected wake before EOF: {other:?}"),
        }
    };
    peer.join().unwrap();
    assert_eq!(runtime(&app, card).session.id, actor);
    assert!(runtime(&app, card).queued.is_some());
    assert_eq!(
        runtime(&app, card).commands.in_flight().unwrap().id,
        command_id
    );

    // Only application delivery order changes. Prompt Accepted precedes EOF;
    // all real Changed wakes are reduced before EOF's wake, while the driver
    // holds CommandFinished(Ok). A User publication need not have arrived.
    let retained_before_late_completion = if completion_first {
        drop(app.update(completed));
        drop(app.handle_chat_ui(Action::Wake(target, disconnected)));
        true
    } else {
        // Drop any returned cleanup/skill Tasks: this proposal must never
        // reach a real daemon or retire a provider during a failing test.
        drop(app.handle_chat_ui(Action::Wake(target, disconnected)));
        let retained = runtime(&app, card)
            .handle()
            .is_some_and(|current| Arc::ptr_eq(current, &handle))
            && !runtime(&app, card).is_draft()
            && runtime(&app, card).composer.text().is_empty()
            && runtime(&app, card).attachments.is_empty()
            && app.chat_ui.retiring == retiring_before;
        drop(app.update(completed));
        retained
    };
    app.persist();
    app.session
        .as_ref()
        .unwrap()
        .flush(remaining(deadline).min(Duration::from_secs(5)))
        .unwrap();
    let saved = app.persistent_workspace();
    let accepted = runtime(&app, card);
    assert!(
        retained_before_late_completion,
        "accepted execution must survive Disconnected before CommandFinished; do not restore its prompt/images as a sendable duplicate or queue retirement"
    );
    assert!(
        accepted
            .handle()
            .is_some_and(|current| Arc::ptr_eq(current, &handle))
    );
    assert!(!accepted.is_draft());
    assert!(accepted.disconnected);
    assert_eq!(accepted.session.id, actor);
    assert_eq!(accepted.session.proof, handle.proof());
    assert_eq!(
        accepted.session.launch.session_id.as_deref(),
        Some("accepted-disconnect-native-thread")
    );
    assert!(accepted.composer.text().is_empty());
    assert!(accepted.attachments.is_empty());
    assert!(accepted.queued.is_none());
    assert!(accepted.commands.is_idle());
    assert_eq!(app.chat_ui.retiring, retiring_before);
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert_eq!(
        app.chat_retry_intent(card, &accepted.session),
        chat::Intent::Restore
    );
    assert!(!saved.chat_drafts.contains_key(&card));
    assert!(!saved.chat_draft_attachments.contains_key(&card));
    let stored = stored(&app, card);
    assert_eq!(stored.id, actor);
    assert_eq!(stored.proof, handle.proof());
    assert_eq!(stored.launch.session_id, accepted.session.launch.session_id);
    let _ = remaining(deadline);
}

#[test]
fn accepted_first_prompt_transport_completion_before_disconnect_is_a_control() {
    accepted_first_prompt_transport_disconnect_case(true, true);
}

#[test]
fn accepted_first_prompt_transport_disconnect_before_completion_keeps_execution() {
    accepted_first_prompt_transport_disconnect_case(false, true);
}

#[test]
fn accepted_reply_without_user_publication_before_disconnect_keeps_execution() {
    accepted_first_prompt_transport_disconnect_case(false, false);
}

#[test]
fn accepted_reply_without_user_publication_completion_first_is_a_control() {
    accepted_first_prompt_transport_disconnect_case(true, false);
}

#[path = "first_start_checkpoint_tests/passive_peer_tests.rs"]
mod passive_peer_tests;

/// Connects `app` to a registry, whose requests are returned.
pub(super) fn connect_registry(
    app: &mut Cagents,
) -> crate::app::workspace_model_sync::TestModelRequests {
    let (published, requests) = test_model_channel();
    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.workspace_model_tx = published;
    requests
}

/// Lists the new `channel`, which holds only `card`, and its project, and
/// answers its seed.
pub(super) fn admit_new_channel(
    app: &mut Cagents,
    requests: &crate::app::workspace_model_sync::TestModelRequests,
    channel: crate::model::ChannelId,
    card: CardId,
) {
    use crate::workspace_model::views::{Pane, Scope};
    let scope = Scope::Channel(channel);
    let seed = std::iter::from_fn(|| requests.try_recv().ok())
        .find(|edit| matches!(edit, ModelEdit::SeedView { scope: seeded, .. } if *seeded == scope))
        .expect("the new channel is published");
    let CardKind::Chat(session) = &app.card_state(card).unwrap().kind else {
        panic!("the channel holds a chat");
    };
    let repository = session.launch.recipe.working_directory.clone();
    // The registry lets a pane go only from a channel and project it lists.
    app.workspace_model
        .projects
        .push(crate::workspace_model::ModelProject {
            repository: repository.clone(),
            name: "acme-api".into(),
            kind: Default::default(),
            ordinal: 1,
        });
    app.workspace_model
        .channels
        .push(crate::workspace_model::ModelChannel {
            id: channel,
            repository,
            title: String::new(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        });
    let mut view = View::empty(channel);
    view.revision = 1;
    view.panes
        .push(Pane::from_card(app.card_state(card).unwrap(), None).unwrap());
    acknowledge_seed(app, seed, view);
}

/// Ends the failed first start in `card`, whose message then goes back to
/// its composer.
pub(super) fn retire_failed_first_send(app: &mut Cagents, card: CardId) {
    let target = app.chat_ui.first_send_rollbacks[&card].target;
    drop(app.update(Message::ChatUi(Action::Retired(target, Ok(())))));
    let view = app
        .workspace_model
        .views
        .iter()
        .find(|view| view.panes.iter().any(|pane| pane.id == card))
        .expect("its channel is shared")
        .clone();
    let read = retired_first_send_read(app, target, view);
    drop(app.update(Message::ChatUi(read)));
}

fn read_retired_first_send(app: &mut Cagents, target: Target, view: View) {
    let read = retired_first_send_read(app, target, view);
    drop(app.handle_chat_ui(read));
}

fn retired_first_send_read(app: &Cagents, target: Target, view: View) -> Action {
    let verified = super::FirstSendWorkspace::View(
        app.workspace_model.identity,
        crate::workspace_model::delta::Mirror::default().install_at(
            view.scope.clone(),
            Some(view),
            app.workspace_model.sequence + 1,
        ),
    );
    Action::FirstSendRollbackRead(target, true, Ok(verified))
}

#[test]
fn cancelling_a_shared_first_send_waits_for_its_own_retirement() {
    use crate::workspace_model::views::{Change, Scope};
    for (received_handle, delayed_edge) in [(false, false), (true, false), (false, true)] {
        let (mut app, _directory, card, target) = fixture_for_provider(Provider::Claude);
        let channel = crate::model::ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                id: channel,
                project_id: ProjectId::new(),
                title: "First send".into(),
                title_source: Default::default(),
                ordinal: 1,
                shared: false,
                cards: vec![card],
                focused: Some(card),
                checkout: None,
            });
        app.workspace_model.identity = uuid::Uuid::new_v4();
        let requests = shared_channel(&mut app, channel, card);
        let (target, attempt, result) = checkpoint(app.start_chat_draft(target));
        drop(app.draft_start_checkpointed(target, attempt, result));
        let started = app.chat_ui.attempt(card).unwrap();
        let start_target = started.target;
        let draft = started.session.clone();
        let mut late_handle = None;
        let admitted = if received_handle || delayed_edge {
            let handle = super::tests::fixture_handle(&app, card, None);
            handle.replace_snapshot_for_test(Snapshot::default());
            let hosted = handle.session();
            if received_handle {
                let view = app
                    .workspace_model
                    .views
                    .iter_mut()
                    .find(|view| view.scope == Scope::Channel(channel))
                    .unwrap();
                view.panes[0].kind = CardKind::Chat(draft.clone());
                drop(app.handle_chat_ui(Action::Ready(
                    start_target,
                    Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
                )));
            } else {
                late_handle = Some(handle);
            }
            hosted
        } else {
            draft.clone()
        };
        let view = app
            .workspace_model
            .views
            .iter_mut()
            .find(|view| view.scope == Scope::Channel(channel))
            .unwrap();
        let mut authoritative = view.clone();
        authoritative.revision += 1;
        authoritative.panes[0].kind = CardKind::Chat(admitted.clone());
        if !delayed_edge {
            *view = authoritative.clone();
            drop(app.reconcile_shared_views());
        }
        while requests.try_recv().is_ok() {}

        let composer = runtime(&app, card).target;
        drop(app.handle_chat_ui(Action::CancelQueued(composer)));
        assert!(app.chat_start_pending(card));
        assert_eq!(
            runtime(&app, card).composer.text(),
            "First prompt remains local"
        );
        assert_eq!(
            app.persistent_workspace().chat_drafts[&card],
            "First prompt remains local"
        );
        drop(app.reconcile_shared_views());
        if !delayed_edge {
            assert_eq!(
                app.card_state(card).unwrap().kind,
                CardKind::Chat(admitted.clone())
            );
        }
        assert!(requests.try_recv().is_err());
        if !received_handle {
            let result = late_handle.ok_or_else(|| chat::StartFailure::retry("lost reply"));
            drop(app.handle_chat_ui(Action::Ready(
                start_target,
                Ready(Arc::new(Mutex::new(Some(result)))),
            )));
        }
        let retirement = app.chat_ui.first_send_rollbacks[&card].target;
        assert!(app.chat_ui.retiring.contains(&retirement));
        let stale = app.chat_ui.next_target(card);
        drop(app.handle_chat_ui(Action::Retired(stale, Ok(()))));
        assert!(app.chat_start_pending(card));
        assert!(requests.try_recv().is_err());
        drop(app.handle_chat_ui(Action::Retired(retirement, Ok(()))));
        assert!(app.chat_start_pending(card));
        assert!(requests.try_recv().is_err());
        if delayed_edge {
            assert_ne!(
                app.workspace_model
                    .views
                    .iter()
                    .find(|view| view.scope == authoritative.scope)
                    .unwrap()
                    .panes[0]
                    .kind,
                authoritative.panes[0].kind
            );
        }
        read_retired_first_send(&mut app, retirement, authoritative);
        assert!(!app.chat_start_pending(card));
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(draft.clone())
        );
        if received_handle || delayed_edge {
            let edits = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
            assert!(edits.iter().any(|edit| matches!(edit, ModelEdit::ChangeView {
                change: Change::Update { before, pane }, ..
            } if before.kind == CardKind::Chat(admitted.clone()) && pane.kind == CardKind::Chat(draft.clone()))),
                "received handle: {received_handle}, delayed edge: {delayed_edge}, edits: {edits:?}");
        }
    }
}

#[test]
fn a_peer_closing_the_pane_ends_its_cancelled_send_rollback_read() {
    let (mut app, _directory, card, target) = fixture_for_provider(Provider::Claude);
    let channel = crate::model::ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            id: channel,
            project_id: ProjectId::new(),
            title: "First send".into(),
            title_source: Default::default(),
            ordinal: 1,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let _requests = shared_channel(&mut app, channel, card);
    let (target, attempt, result) = checkpoint(app.start_chat_draft(target));
    drop(app.draft_start_checkpointed(target, attempt, result));
    let composer = runtime(&app, card).target;
    drop(app.handle_chat_ui(Action::CancelQueued(composer)));
    let retirement = app.chat_ui.first_send_rollbacks[&card].target;
    drop(app.handle_chat_ui(Action::Ready(
        retirement,
        Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
            "lost first-send reply",
        )))))),
    )));
    assert!(app.chat_ui.retiring.contains(&retirement));
    let read = app.handle_chat_ui(Action::Retired(retirement, Ok(())));
    assert!(read.units() > 0);

    // Shared projection drops runtime state through this boundary when it
    // detaches a pane. The in-flight read can still deliver a late answer.
    app.shared_chat_detach(card);
    assert!(!app.chat_ui.first_send_rollbacks.contains_key(&card));

    let late_read = app.handle_chat_ui(Action::FirstSendRollbackRead(
        retirement,
        true,
        Err("workspace is offline".into()),
    ));
    assert_eq!(late_read.units(), 0);
    assert!(!app.chat_start_pending(card));
}

#[test]
fn giving_up_a_first_send_before_admission_restores_the_authoritative_draft() {
    use crate::workspace_model::views::{Change, Pane, Scope};
    for (waiting_for_seed, cancel) in [(true, true), (false, true), (false, false)] {
        let (mut app, _directory, card, composer) = fixture_for_provider(Provider::Claude);
        let source = runtime(&app, card).session.clone();
        let images = runtime(&app, card).attachments.clone();
        let channel = crate::model::ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                id: channel,
                project_id: ProjectId::new(),
                title: "First send".into(),
                title_source: Default::default(),
                ordinal: 1,
                shared: false,
                cards: vec![card],
                focused: Some(card),
                checkout: None,
            });
        app.workspace_model.identity = uuid::Uuid::new_v4();
        let (requests, seed) = if waiting_for_seed {
            let (publisher, requests) = test_model_channel();
            app.workspace_model_tx = publisher;
            app.persist();
            let seed = requests.try_recv().expect("the original draft is seeding");
            let mut view = View::empty(channel);
            view.revision = 1;
            view.panes
                .push(Pane::from_card(app.card_state(card).unwrap(), None).unwrap());
            (requests, Some((seed, view)))
        } else {
            (shared_channel(&mut app, channel, card), None)
        };
        let (target, attempt, result) = checkpoint(app.start_chat_draft(composer));
        drop(app.draft_start_checkpointed(target, attempt, result));
        let candidate = runtime(&app, card).session.clone();
        assert_ne!(candidate.id, source.id);
        assert_eq!(app.first_send_held(card), waiting_for_seed);
        let start = app.chat_ui.attempt(card).map(|attempt| attempt.target);
        if cancel {
            drop(app.handle_chat_ui(Action::CancelQueued(composer)));
        }
        if let Some(start) = start {
            drop(app.handle_chat_ui(Action::Ready(
                start,
                Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
                    "fixture host refused before reserving the candidate",
                )))))),
            )));
            assert!(app.chat_start_pending(card));
            app.persist();
            drop(app.handle_chat_ui(Action::Retired(start, Ok(()))));
            assert!(app.chat_start_pending(card));
            let view = app
                .workspace_model
                .views
                .iter()
                .find(|view| view.scope == Scope::Channel(channel))
                .unwrap()
                .clone();
            read_retired_first_send(&mut app, start, view);
        }
        if let Some((seed, view)) = seed {
            acknowledge_seed(&mut app, seed, view);
        }
        app.persist();
        app.session
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
            .unwrap();
        assert!(!app.chat_start_pending(card));
        assert_eq!(runtime(&app, card).session, source);
        assert_eq!(stored(&app, card), source);
        assert_eq!(
            runtime(&app, card).composer.text(),
            "First prompt remains local"
        );
        assert_eq!(runtime(&app, card).attachments, images);
        assert_eq!(
            app.workspace_model
                .views
                .iter()
                .find(|view| view.scope == Scope::Channel(channel))
                .unwrap()
                .panes[0]
                .kind,
            CardKind::Chat(source)
        );
        assert!(
            !std::iter::from_fn(|| requests.try_recv().ok()).any(|edit| matches!(edit,
            ModelEdit::ChangeView { change: Change::Update { pane, .. }, .. }
                if matches!(&pane.kind, CardKind::Chat(session) if session.id == candidate.id)))
        );
    }
}

/// A first send in a pane on a device that isn't connected asks no daemon:
/// its start fails as unreached, however it would have started, and the
/// message goes back to the composer.
#[test]
fn a_first_send_on_an_unconnected_device_reaches_nothing_and_keeps_the_draft() {
    let (mut app, _directory, card, target) = fixture();
    // Drafts carrying primary-staged attachments off the primary are refused
    // before starting (#7725), so this exercises a text-only first send.
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_attachments(Vec::new());
    let images = runtime(&app, card).attachments.clone();
    let channel = crate::model::ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            id: channel,
            project_id: ProjectId::new(),
            title: "Away".into(),
            title_source: Default::default(),
            ordinal: 1,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
    crate::app::device_keys::place_card_on(&mut app, card, crate::app::device_keys::away());
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let _requests = shared_channel(&mut app, channel, card);
    let (target, attempt, result) = checkpoint(app.start_chat_draft(target));
    drop(app.draft_start_checkpointed(target, attempt, result));
    let attempt = app.chat_ui.attempt(card).expect("the first send starts");
    let (started, session, intent) = (attempt.target, attempt.session.clone(), attempt.intent);
    let unavailable = crate::device::DeviceUnavailable(crate::app::device_keys::away());
    let pane = crate::terminal_ipc::PaneChatStart {
        registry: app.workspace_model.identity,
        card,
        source: session.clone(),
        allow_local: false,
    };
    let failures = [None, Some(pane)].map(|pane_start| {
        let admission = app.workspace_write_admission().expect("writable");
        Cagents::connect_chat_actor(
            admission,
            app.card_endpoint(card),
            session.clone(),
            intent,
            None,
            false,
            None,
            pane_start,
            None,
            None,
            |_| {},
        )
        .err()
        .expect("no daemon is reached")
    });
    for failure in &failures {
        assert_eq!(failure.recovery, chat::Recovery::Unreached);
        assert_eq!(failure.message, unavailable.to_string());
    }
    let [failure, _] = failures;
    drop(app.handle_chat_ui(Action::Ready(
        started,
        Ready(Arc::new(Mutex::new(Some(Err(failure))))),
    )));
    assert_eq!(
        runtime(&app, card).composer.text(),
        "First prompt remains local"
    );
    assert_eq!(runtime(&app, card).attachments, images);
    assert!(runtime(&app, card).queued.is_none());
}

/// An unstarted draft holding primary-staged attachments is refused before
/// starting, during its checkpoint save, and before dispatching its queued
/// first message if its pane is on another device.
#[test]
fn draft_with_attachments_off_primary_is_refused_before_and_during_first_start() {
    let studio = crate::app::device_keys::studio();
    let expected = crate::app::device_refusals::send_attachments_elsewhere_notice(studio);

    // 1. Already off the primary before Send: refused immediately without checkpointing.
    let (mut app, _directory, card, target) = fixture();
    let images = runtime(&app, card).attachments.clone();
    assert!(!images.is_empty());
    crate::app::device_keys::place_card_on(&mut app, card, studio);
    assert_send_refusal(
        target,
        SendRefusal::AttachmentsElsewhere,
        "First prompt remains local",
        || {
            drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        },
    );
    assert!(app.chat_ui.draft_checkpoints.is_empty());
    assert!(app.chat_ui.attempt(card).is_none());
    assert_eq!(
        runtime(&app, card).composer.text(),
        "First prompt remains local"
    );
    assert_eq!(runtime(&app, card).attachments, images);
    assert_eq!(runtime(&app, card).composer_note(), Some(expected.as_str()));

    // 2. Moves off the primary while the first-start checkpoint is saving:
    // checkpoint completion releases the save and keeps the draft in the composer.
    let (mut app, _directory, card, target) = fixture();
    crate::app::device_keys::place_card_on(&mut app, card, crate::device::DeviceKey::Primary);
    let images = runtime(&app, card).attachments.clone();
    let (saved_target, attempt, result) = checkpoint(app.start_chat_draft(target));
    crate::app::device_keys::place_card_on(&mut app, card, studio);
    drop(app.draft_start_checkpointed(saved_target, attempt, result));
    assert!(app.chat_ui.draft_checkpoints.is_empty());
    assert!(app.chat_ui.attempt(card).is_none());
    assert!(runtime(&app, card).queued.is_none());
    assert_eq!(
        runtime(&app, card).composer.text(),
        "First prompt remains local"
    );
    assert_eq!(runtime(&app, card).attachments, images);
    assert_eq!(runtime(&app, card).composer_note(), Some(expected.as_str()));

    // 3. Moves off the primary while the first message is queued awaiting
    // dispatch: dispatch reverts the draft and returns its attachments.
    let (mut app, _directory, card, target) = fixture();
    let images = runtime(&app, card).attachments.clone();
    let (saved_target, attempt, result) = checkpoint(app.start_chat_draft(target));
    drop(app.draft_start_checkpointed(saved_target, attempt, result));
    let handle = Arc::new(ClientHandle::fixture(
        runtime(&app, card).session.clone(),
        Snapshot {
            ready: true,
            ..Snapshot::default()
        },
    ));
    app.chat_runtime_mut(target).unwrap().connection = Connection::Live(handle);
    crate::app::device_keys::place_card_on(&mut app, card, studio);
    drop(app.dispatch_queued(target));
    let draft = runtime(&app, card);
    assert!(draft.is_draft());
    assert!(draft.queued.is_none());
    assert_eq!(draft.composer.text(), "First prompt remains local");
    assert_eq!(draft.attachments, images);
    assert_eq!(draft.error.as_deref(), Some(expected.as_str()));
}

/// A Claude draft with its own options, a picture and a file, whose first send
/// storage has really refused because it holds another identity for the pane.
/// Returns the app, its directory, and the draft's card, target and channel.
fn identity_refused_draft() -> (
    Cagents,
    tempfile::TempDir,
    CardId,
    Target,
    crate::model::ChannelId,
) {
    let (mut app, directory, card, target) = fixture_for_provider(Provider::Claude);
    let channel = crate::model::ChannelId::new();
    let durable = Arc::make_mut(&mut app.durable);
    durable.channels.push(crate::model::ProjectChannel {
        id: channel,
        project_id: ProjectId::new(),
        title: "Release".into(),
        title_source: Default::default(),
        ordinal: 1,
        shared: false,
        cards: vec![card],
        focused: Some(card),
        checkout: None,
    });
    durable.active_channel = Some(channel);

    let mut source = runtime(&app, card).session.clone();
    set_draft_permission_mode(&mut source.launch.recipe, Provider::Claude, "plan");
    source
        .launch
        .recipe
        .environment
        .insert("FIXTURE_OPTION".into(), "kept".into());
    let choice = (Some("opus".to_owned()), Some("high".to_owned()));
    draft_choice::set(&mut source, &choice);
    app.replace_chat_conversation(card, source.clone());
    let draft = app.chat_card_runtime_mut(target).unwrap();
    draft.session = source.clone();
    draft.draft_model_chosen = true;
    draft.draft_mode_chosen = true;
    let snapshot = Arc::make_mut(&mut draft.snapshot);
    (snapshot.selected_model, snapshot.reasoning) = choice;
    snapshot.permission_mode = Some("plan".into());
    let mut attachments = draft.attachments.clone();
    attachments.push(Attachment::file(directory.path().join("notes.txt")));
    draft.replace_attachments(attachments);
    app.persist();
    let writer = app.session.as_ref().unwrap();
    writer.flush(Duration::from_secs(5)).unwrap();

    let mut foreign = source.clone();
    foreign.id = TerminalId::new();
    writer
        .operation_store()
        .replace_chat_identity(card, source.id, &foreign)
        .unwrap();
    refuse_send(&mut app, target);
    (app, directory, card, target, channel)
}

/// Sends `target`'s draft and delivers storage's refusal of its identity.
fn refuse_send(app: &mut Cagents, target: Target) {
    let (target, attempt, result) = checkpoint(app.start_chat_draft(target));
    assert!(
        matches!(
            &result,
            Err(crate::session::PaneSaveRefusal::Identity { .. })
        ),
        "{result:?}"
    );
    drop(app.update(Message::ChatUi(Action::DraftStartCheckpointed(
        target, attempt, result,
    ))));
    assert!(runtime(app, target.card).identity_refused());
}

fn move_draft(app: &mut Cagents, target: Target) {
    drop(app.update(Message::ChatUi(Action::MoveDraftToNewChat(target))));
}

fn open_cards(app: &Cagents) -> Vec<CardId> {
    app.workspace.order().collect()
}

/// Whether `card`'s pane draws the move's button, and whether a click on it
/// asks for the move.
fn move_button(app: &Cagents, target: Target) -> Option<bool> {
    use super::test_support::{button_bounds, centre, click, laid_out};
    use iced::{advanced::Layout, mouse::Cursor};

    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(700.0, 800.0));
    let mut view = app.chat_view(target.card);
    let (mut tree, node) = laid_out(&mut view, &renderer, viewport.size());
    let accessible = view
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, Cursor::Unavailable);
    let button = button_bounds(&accessible, "Move draft to new chat")?;
    let mut messages = vec![];
    click(
        &mut view,
        &mut tree,
        Layout::new(&node),
        &renderer,
        Cursor::Available(centre(button)),
        &viewport,
        &mut messages,
    );
    Some(messages.iter().any(|message| {
        matches!(message, Message::ChatUi(Action::MoveDraftToNewChat(found)) if *found == target)
    }))
}

/// The channels `card` is filed in.
fn channels_of(app: &Cagents, card: CardId) -> Vec<crate::model::ChannelId> {
    app.durable
        .channels
        .iter()
        .filter(|channel| channel.cards.contains(&card))
        .map(|channel| channel.id)
        .collect()
}

#[test]
fn an_identity_refused_draft_moves_whole_to_one_new_chat_and_is_not_sent() {
    let (mut app, _directory, card, target, channel) = identity_refused_draft();
    app.chrome_ui
        .user_titles
        .insert(card, "Ship checklist".into());
    app.chat_card_runtime_mut(target).unwrap().mode_before_plan = Some("acceptEdits".into());
    let source = runtime(&app, card).session.clone();
    let attachments = runtime(&app, card).attachments.clone();
    assert_eq!(attachments.len(), 2, "a picture and a file");
    let before = open_cards(&app);
    assert_eq!(move_button(&app, target), Some(true));

    move_draft(&mut app, target);

    let moved = app.workspace.focused().unwrap();
    assert!(!before.contains(&moved));
    let new = runtime(&app, moved);
    assert!(new.is_draft());
    assert_eq!(new.composer.text(), "First prompt remains local");
    assert_eq!(new.attachments, attachments);
    assert_eq!(new.error, None);
    // The same chat under a new identity: folder, account, permissions and
    // every other launch option, and the model chosen for it.
    assert_ne!(new.session.id, source.id);
    assert_eq!(new.session.launch.provider, source.launch.provider);
    assert_eq!(new.session.launch.recipe, source.launch.recipe);
    assert_eq!(
        draft_choice::get(&new.session),
        Some((Some("opus".into()), Some("high".into())))
    );
    assert_eq!(new.snapshot.selected_model.as_deref(), Some("opus"));
    assert_eq!(new.snapshot.reasoning.as_deref(), Some("high"));
    assert_eq!(new.snapshot.permission_mode.as_deref(), Some("plan"));
    assert_eq!(new.mode_before_plan.as_deref(), Some("acceptEdits"));
    assert_eq!(channels_of(&app, moved), [channel]);
    assert_eq!(
        app.pane_notice_title(moved).as_deref(),
        Some("Ship checklist")
    );
    // Nothing was sent.
    no_starter(&app, moved);
    assert!(app.chat_ui.draft_checkpoints.is_empty());

    // The press that was still on its way finds nothing to move.
    let after = app.durable.cards.len();
    move_draft(&mut app, target);
    assert_eq!(app.durable.cards.len(), after);

    // The pane that could never send it goes, once the keyboard has left it.
    assert_eq!(
        app.workspace.pending_close().map(|close| close.unmounting),
        Some(card)
    );
    drop(app.update(Message::CommitClose(card)));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert_eq!(app.workspace.focused(), Some(moved));
    assert_eq!(
        runtime(&app, moved).composer.text(),
        "First prompt remains local"
    );

    // Storage holds the draft in the new pane only, and the old one closed,
    // though it never took that pane's identity.
    let writer = app.session.as_ref().unwrap();
    let _ = writer.flush(Duration::from_secs(5));
    let store = writer.operation_store();
    let saved = store.load_workspace(app.durable.id, None).unwrap().unwrap();
    assert_eq!(saved.chat_drafts[&moved], "First prompt remains local");
    assert_eq!(saved.chat_draft_attachments[&moved], attachments);
    assert!(!saved.chat_drafts.contains_key(&card));
    assert!(!saved.chat_draft_attachments.contains_key(&card));
    assert!(
        !store
            .load_card(card, None)
            .unwrap()
            .unwrap()
            .existence
            .is_open()
    );

    // The new chat's first save goes through, which is what the move is for.
    let target = runtime(&app, moved).target;
    let (_, _, result) = checkpoint(app.start_chat_draft(target));
    assert!(result.is_ok(), "{result:?}");
}

/// Outside any channel the new chat joins its source's view.
#[test]
fn an_identity_refused_draft_in_a_folders_view_moves_within_it() {
    let (mut app, directory, card, target, _) = identity_refused_draft();
    let view = directory.path().to_owned();
    let durable = Arc::make_mut(&mut app.durable);
    durable.channels.clear();
    durable.active_channel = None;
    durable.card_scopes.insert(card, view.clone());
    app.active_workspace = Some(view.clone());

    move_draft(&mut app, target);

    let moved = app.workspace.focused().unwrap();
    assert_ne!(moved, card);
    assert_eq!(app.durable.card_scopes.get(&moved), Some(&view));
    assert_eq!(
        runtime(&app, moved).composer.text(),
        "First prompt remains local"
    );
    assert_eq!(runtime(&app, moved).attachments.len(), 2);
}

#[test]
fn a_draft_that_cannot_move_stays_exactly_where_it_was() {
    let unchanged = |app: &Cagents, card, before: &[CardId], attachments: &[Attachment], case| {
        assert_eq!(open_cards(app), before, "{case}");
        let draft = runtime(app, card);
        assert_eq!(
            draft.composer.text(),
            "First prompt remains local",
            "{case}"
        );
        assert_eq!(draft.attachments, attachments, "{case}");
        assert!(
            draft.identity_refused(),
            "{case}: the way out stays offered"
        );
    };

    let (mut app, directory, card, target, _) = identity_refused_draft();
    let before = open_cards(&app);
    let attachments = runtime(&app, card).attachments.clone();

    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
    assert_eq!(move_button(&app, target), None);
    move_draft(&mut app, target);
    unchanged(&app, card, &before, &attachments, "workspace held");
    assert_eq!(
        runtime(&app, card).composer_note(),
        Some(WORKSPACE_HOLDS_CHANGE)
    );
    app.set_workspace_reopening(None);

    // A file still being chosen would arrive in the pane the draft had left.
    crate::app::chat_ui::with_attachment_chooser_open_for_test(&mut app, card, |app| {
        assert_eq!(move_button(app, target), Some(false));
        move_draft(app, target);
        unchanged(app, card, &before, &attachments, "file chooser open");
    });

    // Another device's window is taking it.
    app.chat_card_runtime_mut(target).unwrap().placing = Some(new_chat_scope::Placing {
        device: "studio".into(),
        offered: None,
    });
    assert_eq!(move_button(&app, target), Some(false));
    move_draft(&mut app, target);
    unchanged(&app, card, &before, &attachments, "on its way to a device");
    app.chat_card_runtime_mut(target).unwrap().placing = None;

    app.project_ui.begin_deleting(directory.path().to_owned());
    move_draft(&mut app, target);
    unchanged(&app, card, &before, &attachments, "worktree being deleted");
    assert_eq!(
        runtime(&app, card).composer_note(),
        Some("That worktree is being deleted. A new chat can't start there.")
    );
}

#[test]
fn only_an_identity_refusal_offers_to_move_the_draft() {
    let (mut app, _directory, card, target) = fixture();
    let before = open_cards(&app);
    app.session.as_mut().unwrap().shutdown();
    let (saved, attempt, result) = checkpoint(app.start_chat_draft(target));
    assert!(result.is_err());
    drop(app.update(Message::ChatUi(Action::DraftStartCheckpointed(
        saved, attempt, result,
    ))));
    assert!(runtime(&app, card).error.is_some());
    assert_eq!(move_button(&app, target), None);
    move_draft(&mut app, target);
    assert_eq!(open_cards(&app), before);
    assert_eq!(
        runtime(&app, card).composer.text(),
        "First prompt remains local"
    );

    // An error that replaces the refusal takes its button away with it.
    let (mut app, _directory, card, target, _) = identity_refused_draft();
    app.chat_card_runtime_mut(target).unwrap().error = Some("Another failure".into());
    assert_eq!(move_button(&app, target), None);
    let before = open_cards(&app);
    move_draft(&mut app, target);
    assert_eq!(open_cards(&app), before);
    assert_eq!(runtime(&app, card).attachments.len(), 2);
}
