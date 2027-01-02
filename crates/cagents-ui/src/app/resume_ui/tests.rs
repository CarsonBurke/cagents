use super::*;
use crate::ui_controls::Icon;
use cagents_conversation_history::{
    remote::Unheard,
    wire::{Heard, Messages, Passage},
};
use view::{Search, resume_reaches, resume_warning};

/// As a scan finds conversations, the counts climb, and the segments
/// keep their place rather than shuffling along the bar.
#[test]
fn climbing_counts_keep_the_reach_segments_in_place() {
    use cosmic::iced::advanced::{layout, widget::Tree};
    let scope = Scope {
        reach: Reach::Project,
        project: "project".into(),
        roots: Vec::new(),
        worktree: Some(WorktreeScope {
            label: "fix-auth".into(),
            roots: Vec::new(),
            nested: Vec::new(),
        }),
        ..Scope::default()
    };
    let segments = |unsent: bool, counts: [usize; 4]| {
        let mut bar = resume_reaches(&scope, unsent, &counts);
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(bar.as_widget());
        let node = bar.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 80.0)),
        );
        // The bar and each segment in it; a segment's label and count
        // center in the room it keeps, so they may move within it.
        let segments: Vec<iced::Rectangle> = node
            .children()
            .iter()
            .flat_map(|bar| bar.children().iter().map(layout::Node::bounds))
            .collect();
        assert_eq!(segments.len(), 3 + usize::from(unsent), "{counts:?}");
        (node.size(), segments)
    };
    for unsent in [false, true] {
        let first = segments(unsent, [1, 4, 9, 1]);
        for counts in [[12, 40, 98, 12], [120, 400, 999, 120]] {
            assert_eq!(segments(unsent, counts), first, "{counts:?}");
        }
    }
}

/// A conversation saved while cagents exported Claude's default home and
/// the same conversation found under a launch that leaves the CLI to
/// resolve it are one listing, kept in one history.
#[test]
fn exporting_the_default_home_or_not_lists_one_conversation() {
    let mut exported = LaunchRecipe::shell("/w".into()).unwrap();
    exported.environment.insert("HOME".into(), "/home/a".into());
    let mut resolved = exported.clone();
    exported
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), "/home/a/.claude".into());
    resolved.environment.remove("CLAUDE_CONFIG_DIR");
    assert_eq!(
        identity(Provider::Claude, Some("id"), &exported),
        identity(Provider::Claude, Some("id"), &resolved)
    );
    let mut other = exported.clone();
    other
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), "/home/a/work".into());
    assert_ne!(
        identity(Provider::Claude, Some("id"), &other),
        identity(Provider::Claude, Some("id"), &resolved)
    );
}

/// Its history doesn't say who chose the account.
#[test]
fn a_chat_from_history_leaves_a_spent_account_only_where_cagents_chooses() {
    use crate::account::routing::Hold;
    for (automatic, hold) in [(true, Some(Hold::Preferred)), (false, None)] {
        let account = Account::system(Provider::Claude);
        let seed = seed(&account, "/project".into(), automatic).unwrap();
        assert_eq!(Hold::recorded(&seed.launch.recipe), hold);
    }
}

fn saved(directory: &Path) -> SavedConversation {
    let mut session = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        directory.into(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    session.launch.session_id = Some("f0e49307-af96-4edd-b23f-60b185fe4fea".into());
    // A saved conversation that ran carries the proof of its last start.
    session.proof = Some(crate::model::HostSessionProof {
        host_session_id: "saved-owner".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "saved-incarnation".into(),
    });
    SavedConversation {
        card: CardId::new(),
        title: "Review peripheral Rust modules".into(),
        session,
        open: false,
        updated_at_unix_ms: 1,
    }
}

/// A picker listing one Claude conversation discovered at a real path and
/// one saved conversation, as indexing would leave them.
fn discovered_claude_picker() -> (Cagents, tempfile::TempDir, PathBuf, CardId, CardId) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovered.jsonl");
    std::fs::write(&path, "fixture transcript").unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    let row = Row::found(
        catalog::Found {
            seed: 0,
            path: path.clone(),
            title: "Discovered conversation".into(),
            summary: Arc::new(scan::Summary {
                directory: directory.path().into(),
                ..Default::default()
            }),
            bytes: 10,
            titled: true,
            named: true,
            updated_at_unix_ms: 2,
        },
        Provider::Claude,
        "Fixture".into(),
        "Project".into(),
    );
    let discovered = row.card;
    let saved = Row::saved(saved(directory.path()), "Fixture".into(), "Project".into());
    let retained = saved.card;
    app.resume_ui.rows = vec![row, saved];
    app.refilter_resume();
    (app, directory, path, discovered, retained)
}

/// Chooses `card` and returns the transcript check's receipt.
async fn check_transcript(app: &mut Cagents, card: CardId) -> Action {
    let check = app.update_resume(Action::Resume(card));
    assert!(app.resume_ui.loading);
    let mut replies = iced::runtime::task::into_stream(check).unwrap();
    let Some(iced::runtime::Action::Output(cosmic::Action::App(Message::ResumeConversation(
        reply @ Action::TranscriptChecked { .. },
    )))) = replies.next().await
    else {
        panic!("choosing a discovered Claude row checks its transcript");
    };
    reply
}

#[tokio::test]
async fn a_present_claude_transcript_resumes_its_row() {
    let (mut app, _directory, _path, discovered, _) = discovered_claude_picker();
    let reply = check_transcript(&mut app, discovered).await;
    assert!(matches!(
        reply,
        Action::TranscriptChecked { missing: false, .. }
    ));
    drop(app.update_resume(reply));
    assert!(app.resume_ui.transcript_check.is_none());
    assert!(app.resume_ui.withdrawn.is_none());
    assert!(
        app.resume_ui.rows.iter().any(|row| row.card == discovered),
        "a present transcript keeps its row"
    );
    assert!(
        app.resume_ui
            .error
            .as_deref()
            .is_none_or(|error| !error.contains("transcript is missing")),
        "{:?}",
        app.resume_ui.error
    );
}

#[tokio::test]
async fn a_removed_claude_transcript_withdraws_only_its_discovered_row() {
    let (mut app, _directory, path, discovered, retained) = discovered_claude_picker();
    std::fs::remove_file(&path).unwrap();
    let reply = check_transcript(&mut app, discovered).await;
    assert!(matches!(
        reply,
        Action::TranscriptChecked { missing: true, .. }
    ));
    let old = reply.clone();
    drop(app.update_resume(reply));
    assert!(app.resume_ui.open);
    assert!(!app.resume_ui.loading);
    assert_eq!(app.resume_ui.rows.len(), 1);
    assert_eq!(app.resume_ui.rows[0].card, retained);
    assert_eq!(
        app.resume_ui.error.as_deref(),
        Some(missing_transcript_withdrawn("Discovered conversation").as_str())
    );
    assert_eq!(app.resume_ui.withdrawn.as_ref(), Some(&path));
    assert!(app.card_state(discovered).is_none());

    drop(app.update_resume(Action::Close));
    app.resume_ui.open = true;
    app.resume_ui.error = None;
    drop(app.update_resume(old));
    assert!(
        app.resume_ui.error.is_none(),
        "a closed picker does not accept an old receipt"
    );
}

/// Delivers `entries` to an open picker as indexing would.
fn list(app: &mut Cagents, generation: u64, entries: Vec<SavedConversation>) {
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(entries, Vec::new()),
    ));
    let _ = app.update_resume(Action::Indexed(generation, Progress::Counted(0)));
}

/// The start page reads the conversations once, keeps its rows while the
/// reader looks on, and gives them up with the page.
#[test]
fn the_start_page_lists_the_latest_conversations_while_it_shows() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let _ = app.sync_start_page_conversations(true);
    assert!(app.resume_ui.on_page && !app.resume_ui.open);
    assert!(app.start_page_conversations_pending());
    let generation = app.resume_ui.generation;
    let _ = app.sync_start_page_conversations(true);
    assert_eq!(app.resume_ui.generation, generation, "read once");

    let entries = (0..5).map(|_| saved(directory.path())).collect();
    list(&mut app, generation, entries);
    assert_eq!(app.latest_conversations(3).len(), 3);

    let _ = app.sync_start_page_conversations(false);
    assert!(!app.resume_ui.on_page);
    assert!(app.latest_conversations(3).is_empty());
}

/// A press held on a chat the start page lists stays with that chat when a
/// newer one is found and takes its place in the list.
#[test]
fn a_press_held_on_the_start_page_opens_no_chat_that_arrived_meanwhile() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::mouse::{Button, Cursor, Event as Mouse};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    drop(app.sync_start_page_conversations(true));
    let generation = app.resume_ui.generation;
    let older = saved(directory.path());
    drop(app.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![older.clone()], vec![older.session.clone()]),
    )));

    let mut renderer = crate::app::tests::headless_renderer();
    let mut cache = Cache::default();
    let mut resumed = |app: &Cagents, events: &[iced::Event]| {
        let rows: Element<'_, Message> =
            widget::column::with_children(app.latest_conversations(3)).into();
        let mut window = UserInterface::build(
            rows,
            iced::Size::new(600.0, 400.0),
            std::mem::take(&mut cache),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = window.update(
            events,
            Cursor::Available(iced::Point::new(300.0, 10.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        cache = window.into_cache();
        messages
            .into_iter()
            .filter_map(|message| match message {
                Message::ResumeConversation(Action::Resume(card)) => Some(card),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let press = iced::Event::Mouse(Mouse::ButtonPressed(Button::Left));
    let release = iced::Event::Mouse(Mouse::ButtonReleased(Button::Left));
    assert_eq!(
        resumed(&app, &[press.clone(), release.clone()]),
        [older.card]
    );

    assert!(resumed(&app, std::slice::from_ref(&press)).is_empty());
    drop(app.update_resume(Action::Indexed(
        generation,
        Progress::Found {
            conversations: vec![found(directory.path(), "Newer", 2)],
            keys: Vec::new(),
            titles: Vec::new(),
            matched: Vec::new(),
            read: 1,
        },
    )));
    let newer = app.resume_ui.row_at(0).unwrap().card;
    assert_ne!(newer, older.card, "the newest is first");
    assert!(resumed(&app, std::slice::from_ref(&release)).is_empty());
    assert_eq!(resumed(&app, &[press, release]), [newer]);
}

/// The list names a bot's chat by its bot where the chat has no name, which a
/// permission request it opened with isn't.
#[test]
fn a_bots_unnamed_chats_are_listed_by_the_bots_name() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let mut bot = crate::automation_ui::test_support::automation().summary(None);
    bot.id = uuid::Uuid::new_v4();
    bot.name = "Permission reviewer".into();
    let folder = PathBuf::from(format!("/fixture/bots/{}", bot.id));
    crate::app::bot_place::tests::list(&mut app, std::slice::from_ref(&bot));

    let heading = "[cagents permission request from session c50f9174]";
    let named = |title: &str, folder: &Path| {
        let mut entry = saved(folder);
        entry.title = title.into();
        entry.session.launch.session_id = Some("fixture-conversation".into());
        let row = Row::saved(entry, String::new(), String::new());
        app.unnamed_row_name(&row).unwrap_or(row.title)
    };
    assert_eq!(named(heading, &folder), "Permission reviewer");
    assert_eq!(named("", &folder), "Permission reviewer");
    assert_eq!(
        named("Which tests to allow", &folder),
        "Which tests to allow"
    );
    assert_eq!(
        named(heading, Path::new("/fixture/project")),
        crate::workspace_model::NEW_CHAT
    );

    // So is one its agent lists, and a saved one the agent titles so.
    let seed = antigravity_seed(&folder);
    let mut kept = saved(&folder);
    kept.session = seed.clone();
    kept.session.launch.session_id = Some(KEPT.into());
    kept.title = "Earlier".into();
    let generation = reopen(&mut app);
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![kept], vec![seed]),
    ));
    assert_eq!(listed_titles(&app), [("Earlier", false)]);
    let listing = vec![
        conversation(OUTSIDE, &folder, heading, 40),
        conversation(KEPT, &folder, heading, 20),
        conversation(ANOTHER, Path::new("/fixture/project"), heading, 10),
    ];
    listened(&mut app, Some(listing), &[]);
    assert_eq!(
        listed_titles(&app),
        [
            ("Permission reviewer", false),
            ("Permission reviewer", false),
            (crate::workspace_model::NEW_CHAT, false),
        ]
    );
}

/// A saved conversation the service must prepare: its retained actor
/// either still runs or has ended.
fn retained(directory: &Path) -> SavedConversation {
    let mut entry = saved(directory);
    entry.session.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    assert!(entry.session.has_valid_native_continuity());
    entry
}

/// The reconnect-only successor the daemon allocates for the ended actor
/// of `source`, never another retained actor.
fn successor(source: &chat::Session) -> chat::Session {
    let mut prepared = source.clone();
    prepared.reset_owned_codex_listener();
    prepared.id = TerminalId::new();
    prepared.proof = None;
    prepared.terminal = None;
    prepared.native_continuity = chat::NativeContinuity::ReconnectOnly;
    prepared
}

fn exited_queue(messages: impl Into<Vec<chat::QueuedMessage>>) -> Arc<chat::ExitedQueue> {
    Arc::new(chat::ExitedQueue {
        messages: messages.into(),
        account_scope: Some([7; 32]),
        confirmed_session: Some("f0e49307-af96-4edd-b23f-60b185fe4fea".into()),
    })
}

fn answer_queue_scope(app: &mut Cagents, card: CardId, account: Option<[u8; 32]>) {
    let CardKind::Chat(session) = app.card_state(card).unwrap().kind.clone() else {
        panic!("the receiver is a native chat");
    };
    let attempt = app.resume_ui.queue_queries[&card];
    drop(app.update_resume(Action::QueueRecipientScope(
        card,
        attempt,
        Box::new(session),
        account,
        Vec::new(),
    )));
}

fn prepared_answer(
    card: CardId,
    attempt: u64,
    result: Result<Option<Box<chat::Session>>, String>,
) -> Action {
    Action::Prepared(card, attempt, result, None)
}

/// Whether this is the process `test` runs its body in. A device is selected
/// for a whole process and saved in its config directory, so such a test runs
/// again on its own, with directories of its own. `child` marks that run.
fn in_own_process(child: &str, test: &str) -> bool {
    if std::env::var_os(child).is_some() {
        return true;
    }
    let root = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(child, "1")
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[test]
fn a_removed_device_worktree_draft_survives_reload_and_waits_for_a_current_destination() {
    const CHILD: &str = "CAGENTS_TEST_REMOVED_DEVICE_DRAFT";
    const TEST: &str = "app::resume_ui::tests::a_removed_device_worktree_draft_survives_reload_and_waits_for_a_current_destination";
    if !in_own_process(CHILD, TEST) {
        return;
    }
    crate::device::save(crate::device::Device {
        name: "draft-device".into(),
        host: "fixture-device".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("draft-device")).unwrap();

    let directory = tempfile::tempdir().unwrap();
    let source = saved(directory.path());
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(CardState {
        id: source.card,
        generation: durable.generation,
        title: source.title.clone(),
        width_fraction: 0.5,
        existence: project_ui::removed_existence(project_ui::WORKTREE_REMOVED),
        kind: CardKind::Chat(source.session.clone()),
    });
    let draft = crate::model::KeptChatDraft {
        text: "Recover the draft from the deleted checkout".into(),
        attachments: vec![chat::Attachment::file("/device/shared-note.txt")],
        closed_at_unix_ms: unix_millis(),
        ..Default::default()
    };
    durable.kept_chat_drafts.insert(source.card, draft.clone());
    let snapshot = app.persistent_workspace();
    let database = directory.path().join("device-window.sqlite");
    let boot = crate::model::BootId::new("fixture-boot");
    let store = crate::persistence::StateStore::open(&database, boot.clone()).unwrap();
    store
        .save_workspace(
            &snapshot,
            crate::persistence::SnapshotBase {
                workspace: 0,
                cards: &std::collections::BTreeMap::new(),
            },
        )
        .unwrap();
    drop(store);
    drop(app);

    let store = crate::persistence::StateStore::open(&database, boot).unwrap();
    let read = store.load_workspace(snapshot.id, None).unwrap().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace = Cagents::rebuild_workspace(&read);
    app.chat_ui = chat_ui::State::for_workspace(&read);
    app.durable = Arc::new(read);
    let reopen = |app: &mut Cagents| {
        drop(app.run_workspace_command(
            crate::workspace_widget::GlobalShortcut::ReopenPane,
            keyboard::Modifiers::empty(),
        ));
        let recovery = app.resume_ui.kept_draft_recovery.as_ref().unwrap();
        assert_eq!(recovery.entry.card, source.card);
        assert_eq!(app.durable.kept_chat_drafts[&source.card], draft);
        recovery.attempt
    };

    let local_only = directory.path().join("local-only");
    std::fs::create_dir(&local_only).unwrap();
    app.active_workspace = Some(local_only);
    let first = reopen(&mut app);
    drop(app.update_resume(Action::KeptDraftDirectory(
        first,
        Err("the device directory does not exist".into()),
    )));
    assert_eq!(app.durable.kept_chat_drafts[&source.card], draft);

    let remote_only = directory.path().join("device-only");
    app.active_workspace = Some(remote_only.clone());
    let second = reopen(&mut app);
    app.workspace_view_generation = app.workspace_view_generation.wrapping_add(1);
    drop(app.update_resume(Action::KeptDraftDirectory(second, Ok(remote_only.clone()))));
    assert_eq!(app.durable.kept_chat_drafts[&source.card], draft);

    let third = reopen(&mut app);
    drop(app.update_resume(Action::KeptDraftDirectory(second, Ok(remote_only.clone()))));
    assert_eq!(app.durable.kept_chat_drafts[&source.card], draft);
    drop(app.update_resume(Action::KeptDraftDirectory(third, Ok(remote_only.clone()))));

    let recovered = app.workspace.focused().unwrap();
    assert_ne!(recovered, source.card);
    let CardKind::Chat(session) = &app.card_state(recovered).unwrap().kind else {
        panic!("the recovered pane is a chat draft");
    };
    assert!(session.is_unstarted());
    assert_eq!(session.launch.recipe.working_directory, remote_only);
    assert!(!remote_only.exists());
    assert!(!app.chat_start_pending(recovered));
    assert_eq!(
        app.chat_composer_text(recovered).as_deref(),
        Some(draft.text.as_str())
    );
    let saved = app.persistent_workspace();
    assert_eq!(saved.chat_drafts[&recovered], draft.text);
    assert_eq!(saved.chat_draft_attachments[&recovered], draft.attachments);
    assert!(!saved.kept_chat_drafts.contains_key(&source.card));
    assert_eq!(
        app.card_state(source.card).unwrap().kind,
        CardKind::Chat(source.session)
    );
}

/// The pane put in place for a reopen, and the attempt it waits on.
fn reopening(app: &Cagents) -> (CardId, u64) {
    let card = app.workspace.focused().expect("the reopened pane");
    (card, app.resume_ui.reopening[&card].attempt)
}

fn hold_workspace(app: &mut Cagents) {
    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
}

#[test]
fn a_resume_selection_waits_without_replacing_or_closing_a_pane() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    app.resume_ui.open = true;
    list(&mut app, 0, vec![entry.clone()]);
    hold_workspace(&mut app);
    let cards = app.durable.cards.len();
    let focused = app.workspace.focused();
    app.resume_ui.replace = focused;
    assert!(!app.resume_row_admitted(&app.resume_ui.rows[0]));
    for action in [Action::Resume(entry.card), Action::Submit] {
        assert_eq!(app.update_resume(action).units(), 0);
        assert!(app.resume_ui.open);
        assert_eq!(app.resume_ui.replace, focused);
        assert_eq!(app.workspace.focused(), focused);
        assert_eq!(app.durable.cards.len(), cards);
        assert!(app.resume_ui.reopening.is_empty());
    }
}

/// A conversation chosen over a pull request form shows beneath the form,
/// which keeps its text and has the keyboard. The Enter that chose it doesn't
/// submit the form, however long it is held.
#[test]
fn a_conversation_chosen_over_a_pull_request_form_leaves_the_form_the_keyboard() {
    use super::super::chat_ui::tests::live_chat_in;
    use crate::app::tests::{
        KeyPress, Keyboard, authorize_pull_request_test, pull_request_test_dialog,
    };
    use keyboard::key::Named;

    for open_already in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.worktree_protections
            .use_fixture_runtime(runtime.path().into());
        let mut entry = saved(directory.path());
        let chosen = live_chat_in(
            &mut app,
            Provider::Claude,
            directory.path(),
            Some("f0e49307-af96-4edd-b23f-60b185fe4fea"),
        );
        let other = live_chat_in(
            &mut app,
            Provider::Claude,
            directory.path(),
            Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
        );
        drop(app.workspace.focus(other));
        if open_already {
            entry.session = saved_chat(&app, chosen).unwrap();
        } else {
            // Never started, it opens for its unsent message, with its input
            // drawn.
            entry.session.launch.session_id = None;
            entry.session.proof = None;
            entry.session.native_continuity = chat::NativeContinuity::ReconnectOnly;
            Arc::make_mut(&mut app.durable).kept_chat_drafts.insert(
                entry.card,
                crate::model::KeptChatDraft {
                    text: "Look at the tests first".into(),
                    closed_at_unix_ms: unix_millis(),
                    ..Default::default()
                },
            );
        }
        let form = pull_request_test_dialog();
        authorize_pull_request_test(&mut app, &form);
        app.dialogs.pull_request = Some(form.clone());
        app.resume_ui.open = true;
        list(&mut app, 0, vec![entry]);
        let panes = app.workspace.order().count();

        let mut window = Keyboard::new(&mut app);
        window.focus(&focus_id());
        window.press(Named::Enter);
        assert!(!window.app.resume_ui.open);
        assert_eq!(window.app.dialogs.pull_request, Some(form));
        assert_eq!(
            window.focused(),
            Some(crate::app::pull_request_dialog_focus_id()),
            "open already: {open_already}"
        );
        let shown = window.app.workspace.focused().unwrap();
        if open_already {
            assert_eq!(shown, chosen);
            assert_eq!(window.app.workspace.order().count(), panes);
        } else {
            assert!(![chosen, other].contains(&shown), "a pane of its own");
        }
        assert!(!window.app.landed_on(shown), "it was chosen");

        let mut submits = |repeat| {
            let enter = KeyPress::named(Named::Enter).repeat(repeat).event();
            let (messages, _) = window.deliver_event(enter);
            messages
                .iter()
                .any(|message| matches!(message, Message::SubmitPullRequest))
        };
        assert!(!submits(true), "still held from the picker");
        assert!(submits(false), "pressed for the form");
    }
}

#[test]
fn a_resume_selection_can_reveal_the_existing_reader_while_held() {
    use super::super::chat_ui::tests::live_chat_in;

    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat_in(
        &mut app,
        Provider::Claude,
        directory.path(),
        Some("f0e49307-af96-4edd-b23f-60b185fe4fea"),
    );
    let mut entry = saved(directory.path());
    let CardKind::Chat(session) = &app.card_state(card).unwrap().kind else {
        panic!("the reader is a chat");
    };
    entry.session = session.clone();
    app.resume_ui.open = true;
    list(&mut app, 0, vec![entry]);
    hold_workspace(&mut app);
    let count = app.durable.cards.len();
    assert!(app.resume_row_admitted(&app.resume_ui.rows[0]));
    assert!(app.update_resume(Action::Submit).units() > 0);
    assert!(!app.resume_ui.open);
    assert_eq!(app.durable.cards.len(), count);
    assert!(app.resume_ui.reopening.is_empty());
    assert!(!app.chat_start_began(card));
}

#[test]
fn a_preparation_receipt_preserves_the_saved_pane_and_queue_until_writable() {
    use super::super::chat_ui::tests::chat_runtime_attempt;

    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    let prepared = successor(&entry.session);
    drop(app.resume_saved_conversation(entry.clone()));
    let (card, attempt) = reopening(&app);
    hold_workspace(&mut app);
    let receipt = Action::Prepared(
        card,
        attempt,
        Ok(Some(Box::new(prepared.clone()))),
        Some(ReopeningQueue::Retained(exited_queue([
            chat::QueuedMessage::new("held".into(), "Run the tests".into()),
        ]))),
    );
    for action in [receipt.clone(), receipt.clone()] {
        assert_eq!(app.update_resume(action).units(), 0);
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(entry.session.clone())
        );
        assert!(!app.durable.kept_chat_drafts.contains_key(&entry.card));
        assert!(app.reopen_preparing(card));
        assert!(!app.chat_start_began(card));
    }
    assert_eq!(app.resume_ui.held_completions.len(), 1);
    app.set_workspace_reopening(None);
    drop(app.resume_workspace_resume_actions());
    assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(prepared));
    assert!(app.durable.kept_chat_drafts.contains_key(&entry.card));
    let started = chat_runtime_attempt(&app, card);
    assert_eq!(app.resume_workspace_resume_actions().units(), 0);
    assert_eq!(app.update_resume(receipt).units(), 0);
    assert_eq!(chat_runtime_attempt(&app, card), started);
}

#[test]
fn a_preparation_receipt_cannot_commit_into_a_different_registry() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    drop(app.resume_saved_conversation(entry.clone()));
    let (card, attempt) = reopening(&app);
    hold_workspace(&mut app);
    drop(app.update_resume(prepared_answer(
        card,
        attempt,
        Ok(Some(Box::new(successor(&entry.session)))),
    )));

    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.set_workspace_reopening(None);
    assert_eq!(app.resume_workspace_resume_actions().units(), 0);
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Chat(entry.session)
    );
    assert!(app.reopen_failed(card));
    assert!(!app.chat_start_began(card));
}

#[test]
fn a_stop_receipt_waits_for_the_workspace_before_preparing_a_resume() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    let (card, placed) = app.reopen_after_stop(entry.clone(), false);
    let card = card.unwrap();
    drop(placed);
    hold_workspace(&mut app);
    assert_eq!(app.reopen_once_stopped(card, None).units(), 0);
    assert!(app.reopen_awaits_stop(card));

    app.set_workspace_reopening(None);
    assert!(app.resume_workspace_resume_actions().units() > 0);
    assert!(app.reopen_preparing(card));
    assert!(!app.reopen_awaits_stop(card));
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Chat(entry.session)
    );
    assert!(!app.chat_start_began(card));
    assert_eq!(app.reopen_once_stopped(card, None).units(), 0);
    assert_eq!(app.resume_workspace_resume_actions().units(), 0);
}

#[test]
fn a_queue_check_waits_for_writable_before_placing_the_reopening_pane() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    app.resume_ui.open = true;
    app.resume_ui.loading = true;
    app.resume_ui.queued_draft_check = Some(1);
    hold_workspace(&mut app);
    let reply = Action::QueuedDraftChecked(1, Box::new(entry.clone()), None, false);
    assert_eq!(app.update_resume(reply.clone()).units(), 0);
    assert!(app.resume_ui.open && app.resume_ui.loading);
    assert!(app.resume_ui.reopening.is_empty());

    app.set_workspace_reopening(None);
    drop(app.resume_workspace_resume_actions());
    let (card, _) = reopening(&app);
    assert_eq!(app.resume_ui.reopening[&card].entry.card, entry.card);
    assert!(!app.resume_ui.open && !app.resume_ui.loading);
    assert_eq!(app.update_resume(reply).units(), 0);
    assert_eq!(app.resume_ui.reopening.len(), 1);
}

#[test]
fn an_attested_queue_receipt_waits_without_retiring_its_attempt() {
    use super::super::chat_ui::tests::live_chat_in;

    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat_in(
        &mut app,
        Provider::Claude,
        directory.path(),
        Some("f0e49307-af96-4edd-b23f-60b185fe4fea"),
    );
    let CardKind::Chat(session) = &app.card_state(card).unwrap().kind else {
        panic!("the recipient is a chat");
    };
    let answer = Action::QueueRecipientScope(card, 1, Box::new(session.clone()), None, Vec::new());
    app.resume_ui.queue_queries.insert(card, 1);
    hold_workspace(&mut app);
    drop(app.update_resume(answer.clone()));
    assert_eq!(app.resume_ui.queue_queries.get(&card), Some(&1));

    app.set_workspace_reopening(None);
    drop(app.resume_workspace_resume_actions());
    assert!(!app.resume_ui.queue_queries.contains_key(&card));
    assert!(app.resume_ui.held_completions.is_empty());
    assert_eq!(app.update_resume(answer).units(), 0);
}

#[test]
fn a_channel_retirement_receipt_waits_before_reopening_its_conversation() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    let generation = app.resume_ui.generation;
    app.resume_ui.loading = true;
    hold_workspace(&mut app);
    assert_eq!(
        app.finish_deferred_conversation(entry.clone(), generation, None, true, false)
            .units(),
        0
    );
    assert!(app.resume_ui.loading);
    assert!(app.resume_ui.reopening.is_empty());

    app.set_workspace_reopening(None);
    drop(app.resume_workspace_resume_actions());
    let (card, _) = reopening(&app);
    assert_eq!(app.resume_ui.reopening[&card].entry.card, entry.card);
    assert!(!app.resume_ui.loading);
    assert_eq!(app.resume_workspace_resume_actions().units(), 0);
}

#[test]
fn a_busy_picker_reports_refusals_from_a_row_and_enter() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let first = retained(directory.path());
    let mut second = saved(directory.path());
    second.session.launch.session_id = Some("5aec1039-41d2-4f85-88e8-8240e123811a".into());
    app.resume_ui.open = true;
    list(&mut app, 0, vec![second.clone()]);
    app.resume_ui.loading = true;
    app.resume_ui.queued_draft_check = Some(1);

    for action in [Action::Resume(second.card), Action::Submit] {
        app.resume_ui.error = None;
        drop(app.update(Message::ResumeConversation(action)));
        assert_eq!(
            app.resume_ui.error.as_deref(),
            Some("A chat is already opening. Wait for it to open, then try again.")
        );
        assert!(app.resume_ui.open && app.resume_ui.loading);
        assert_eq!(app.resume_ui.queued_draft_check, Some(1));
        assert!(app.resume_ui.reopening.is_empty());
    }
    let refused = |app: &Cagents| {
        app.notices.recent().any(|entry| {
            entry.notice.message
                == "A chat is already opening. Wait for it to open, then try again."
        })
    };
    assert!(refused(&app), "the picker may close before it is read");

    drop(
        app.update(Message::ResumeConversation(Action::QueuedDraftChecked(
            1,
            Box::new(first.clone()),
            None,
            false,
        ))),
    );
    let (card, _) = reopening(&app);
    assert_eq!(app.resume_ui.reopening[&card].entry.card, first.card);
    assert!(!app.resume_ui.open && !app.resume_ui.loading);
    assert!(!refused(&app), "it has opened");
}

#[test]
fn retained_claude_reopen_places_its_pane_before_preparation_answers() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    let source = entry.session.clone();
    // Do not execute this UI task: HOST preparation/retirement is covered
    // by the real-helper tests. This tests placement and reply admission.
    drop(app.resume_saved_conversation(entry.clone()));

    // The pane is there before any answer, holding the saved
    // conversation, and nothing has started in it.
    let (card, attempt) = reopening(&app);
    assert!(app.workspace.order().any(|id| id == card));
    let state = app.card_state(card).unwrap();
    assert!(state.existence.is_open());
    assert_eq!(state.kind, CardKind::Chat(source.clone()));
    assert_eq!(state.title, "Review peripheral Rust modules");
    assert!(!app.cards.contains_key(&card), "drawn as starting");
    assert!(!app.chat_start_began(card));
    assert!(app.chat_start_pending(card));
    assert!(!app.resume_ui.loading, "other chats stay resumable");
    // Returning it to a terminal now would retire the actor being prepared.
    assert!(app.chat_switch_blocker(card).unwrap().contains("reopening"));
    // Its identity is not known yet, so it is neither saved nor shared.
    let saved = app.persistent_workspace();
    assert!(saved.cards.iter().all(|saved| saved.id != card));
    assert_ne!(saved.focused, Some(card));

    let prepared = successor(&source);
    drop(app.update_resume(prepared_answer(
        card,
        attempt,
        Ok(Some(Box::new(prepared.clone()))),
    )));
    // The same pane starts the exact allocation the daemon answered with.
    assert_eq!(app.workspace.focused(), Some(card));
    let state = app.card_state(card).unwrap();
    assert_eq!(state.kind, CardKind::Chat(prepared));
    assert_eq!(state.title, "Review peripheral Rust modules");
    assert!(!app.reopen_pending(card));
    assert!(app.chat_start_began(card), "its start began");
    assert!(
        app.persistent_workspace()
            .cards
            .iter()
            .any(|saved| saved.id == card)
    );
    assert_eq!(app.durable.cards.len(), 1);
}

/// The offer to resume work an update stopped can be taken while the
/// conversation is still reopening. Its message waits for the
/// conversation, and until then is saved like any held message, so
/// closing the app first keeps it as the draft.
#[test]
fn a_resume_message_held_while_reopening_is_kept_as_its_draft() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    drop(app.resume_saved_conversation(entry.clone()));
    let (card, attempt) = reopening(&app);
    drop(app.update_resume(prepared_answer(
        card,
        attempt,
        Ok(Some(Box::new(successor(&entry.session)))),
    )));
    assert!(app.chat_start_began(card));
    assert!(app.chat_start_pending(card), "nothing has attached yet");

    assert!(
        app.resume_lost_work(card, "Carry on".into(), None)
            .is_some(),
        "a reopening conversation takes the message"
    );
    assert_eq!(app.persistent_workspace().chat_drafts[&card], "Carry on");
}

/// Until it is prepared, a reopening pane is not saved, so a message
/// held there would not outlive the window. It refuses the resume, which
/// stays on offer.
#[test]
fn a_pane_still_being_prepared_refuses_a_resume_message() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    drop(app.resume_saved_conversation(entry));
    let (card, _) = reopening(&app);
    assert!(app.reopen_preparing(card));
    assert!(!app.chat_takes_resume(card));
    assert!(
        app.resume_lost_work(card, "Carry on".into(), None)
            .is_none()
    );
}

#[test]
fn reopening_a_closed_chat_puts_its_pane_back_before_any_answer() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    drop(app.select_worktree(directory.path().to_path_buf(), false));
    let entry = retained(directory.path());
    let closed = CardState {
        id: entry.card,
        generation: app.durable.generation,
        title: entry.title.clone(),
        width_fraction: app.settings.default_column_fraction,
        existence: Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: Some("closed by user".into()),
            },
        },
        kind: CardKind::Chat(entry.session.clone()),
    };
    app.recently_closed
        .push((closed, app.active_workspace_destination()));

    drop(app.reopen_closed_pane(entry.card));

    let (card, _) = reopening(&app);
    assert!(app.workspace.order().any(|id| id == card));
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Chat(entry.session.clone())
    );
    assert!(app.recently_closed.is_empty());
    // Asked again meanwhile, it shows the pane already reopening.
    drop(app.resume_saved_conversation(entry));
    assert_eq!(app.durable.cards.len(), 1);
    assert_eq!(app.workspace.focused(), Some(card));
}

#[test]
fn prepared_resume_transfers_a_manual_title_before_publication() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings_path = Some(directory.path().join("settings.toml"));
    app.settings_write_blocked = false;
    let mut entry = retained(directory.path());
    entry.title = "Parser recovery".into();
    app.chrome_ui
        .user_titles
        .insert(entry.card, entry.title.clone());
    let prepared = successor(&entry.session);
    let before_settings = app.settings_persistence.save_generation;
    drop(app.resume_saved_conversation(entry.clone()));
    let (card, attempt) = reopening(&app);
    // The pane carries its manual name while it waits.
    assert_eq!(app.card_state(card).unwrap().title, "Parser recovery");
    drop(app.update_resume(prepared_answer(
        card,
        attempt,
        Ok(Some(Box::new(prepared.clone()))),
    )));

    let card = app.card_state(card).unwrap().clone();
    assert_eq!(card.kind, CardKind::Chat(prepared));
    assert_eq!(card.title, "Parser recovery");
    assert_eq!(app.chrome_ui.user_titles[&card.id], "Parser recovery");
    assert!(app.settings_persistence.save_generation > before_settings);
    app.apply_reported_title(card.id, "Original provider prompt".into());
    assert_eq!(
        app.card_display_title(app.card_state(card.id).unwrap()),
        "Parser recovery"
    );
    assert_eq!(
        app.capture_window_view().user_titles[&card.id],
        "Parser recovery"
    );

    // The saved list keeps the resumed card's own title, and the row
    // shows the manual name over it, whatever provider indexing finds.
    let current = app.card_state(card.id).unwrap();
    let CardKind::Chat(session) = &current.kind else {
        panic!("a resumed chat");
    };
    let saved = SavedConversation {
        card: card.id,
        title: current.title.clone(),
        session: session.clone(),
        open: false,
        updated_at_unix_ms: 2,
    };
    let generation = app.resume_ui.generation;
    app.resume_ui.open = true;
    list(&mut app, generation, vec![saved]);
    drop(app.update_resume(Action::Indexed(
        generation,
        Progress::Found {
            conversations: Vec::new(),
            keys: Vec::new(),
            titles: vec![(card.id, "Original provider prompt".into())],
            matched: Vec::new(),
            read: 1,
        },
    )));
    let row = app
        .resume_ui
        .rows
        .iter()
        .find(|row| row.card == card.id)
        .unwrap();
    assert_eq!(row.title, "Parser recovery");
    assert!(
        matches!(&row.source, Source::Saved(saved) if saved.title == "Original provider prompt")
    );
}

#[test]
fn history_shows_cross_window_name_and_resuming_preserves_own_title_beneath_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let mut entry = retained(directory.path());
    entry.title = "Own conversation title".into();
    // Another window named this pane in the shared workspace model, without
    // this window holding the name in its local `chrome_ui.user_titles`.
    let scope = crate::workspace_model::views::Scope::Channel(crate::model::ChannelId::new());
    app.workspace_model
        .views
        .push(crate::workspace_model::views::View {
            scope: scope.clone(),
            revision: 1,
            panes: vec![crate::workspace_model::views::Pane {
                id: entry.card,
                kind: CardKind::Chat(entry.session.clone()),
                title: entry.title.clone(),
                user_title: Some("Named elsewhere".into()),
                agent_title: None,
                scope: None,
                width_fraction: 0.5,
                pending_terminal_start: false,
            }],
            retired: Vec::new(),
            chat_pane_successions: Vec::new(),
        });
    assert!(!app.chrome_ui.user_titles.contains_key(&entry.card));

    let generation = app.resume_ui.generation;
    app.resume_ui.open = true;
    list(&mut app, generation, vec![entry.clone()]);
    // Transcript indexing must not overwrite the cross-window given name.
    drop(app.update_resume(Action::Indexed(
        generation,
        Progress::Found {
            conversations: Vec::new(),
            keys: Vec::new(),
            titles: vec![(entry.card, "Later transcript title".into())],
            matched: Vec::new(),
            read: 1,
        },
    )));
    let row = app
        .resume_ui
        .rows
        .iter()
        .find(|row| row.card == entry.card)
        .unwrap();
    assert_eq!(row.title, "Named elsewhere");

    // Resuming from History keeps the conversation's own title in `entry.title`
    // (not the user's name) while installing the user's name in `user_titles`.
    let resumed_entry = app.resume_row_entry(row).unwrap();
    assert_eq!(resumed_entry.title, "Own conversation title");
    drop(app.resume_saved_conversation(resumed_entry));
    let (new_card, _) = reopening(&app);
    assert_eq!(
        app.chrome_ui.user_titles.get(&new_card).map(String::as_str),
        Some("Named elsewhere")
    );
    assert_eq!(
        app.card_state(new_card).unwrap().title,
        "Own conversation title"
    );
    assert_eq!(
        app.card_display_title(app.card_state(new_card).unwrap()),
        "Named elsewhere"
    );
}

#[test]
fn unstarted_successor_resumes_through_the_daemon_which_may_refuse_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    // A prepared successor the card closed before it ever started.
    let mut entry = saved(directory.path());
    entry.session.proof = None;
    assert!(chat::is_unstarted_resume_successor(&entry.session));
    let source = entry.session.clone();
    drop(app.resume_saved_conversation(entry.clone()));
    let (card, attempt) = reopening(&app);
    assert!(app.chat_start_pending(card), "the daemon keeps its lineage");
    let mut prepared = source.clone();
    prepared.id = TerminalId::new();
    drop(app.update_resume(prepared_answer(
        card,
        attempt,
        Ok(Some(Box::new(prepared.clone()))),
    )));
    assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(prepared));

    // With no daemon to vouch for it or refuse it, it resumes on its own.
    let mut app = crate::app::tests::context_inspector_test_app(false);
    drop(app.resume_saved_conversation(entry));
    let (card, attempt) = reopening(&app);
    drop(app.update_resume(prepared_answer(card, attempt, Ok(None))));
    let CardKind::Chat(session) = &app.card_state(card).unwrap().kind else {
        panic!("the conversation resumes as a chat");
    };
    assert_ne!(session.id, source.id);
    assert_eq!(session.launch, source.launch);
    assert!(app.chat_start_began(card));
}

#[test]
fn a_refused_preparation_says_so_in_the_pane_and_retry_asks_again() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    let source = entry.session.clone();
    drop(app.resume_saved_conversation(entry));
    let (card, attempt) = reopening(&app);
    // A refusal, such as the daemon not answering in time, is shown where
    // the pane is, as a sentence, and starts nothing.
    let refusal = crate::control::ControlError::ReplyTimeout {
        timeout: Duration::from_secs(5),
        error: crate::terminal_ipc::FrameError::Io(std::io::ErrorKind::TimedOut.into()),
    }
    .told();
    drop(app.update_resume(prepared_answer(card, attempt, Err(refusal))));
    assert!(matches!(app.cards.get(&card),
        Some(CardRuntime::Failed(failure))
            if failure.message() == "The background service did not answer within 5 s."));
    // Switching it to a terminal would reopen what was refused.
    assert!(app.chat_switch_blocker(card).unwrap().contains("Try again"));
    assert!(app.reopen_failed(card));
    assert!(!app.chat_start_pending(card), "Try again is offered");
    assert!(!app.chat_start_began(card));
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Chat(source.clone())
    );
    assert!(
        app.persistent_workspace()
            .cards
            .iter()
            .all(|saved| saved.id != card)
    );
    // The same answer arriving twice changes nothing more.
    drop(app.update_resume(prepared_answer(
        card,
        attempt,
        Ok(Some(Box::new(successor(&source)))),
    )));
    assert!(app.reopen_failed(card));

    // Retry waits for a new answer, and only that one applies.
    drop(app.update(Message::RetryCard(card)));
    assert!(!app.cards.contains_key(&card));
    assert!(app.chat_start_pending(card));
    let retried = app.resume_ui.reopening[&card].attempt;
    assert_ne!(retried, attempt);
    drop(app.update_resume(prepared_answer(
        card,
        attempt,
        Ok(Some(Box::new(successor(&source)))),
    )));
    assert!(app.reopen_preparing(card), "a stale answer is ignored");
    let prepared = successor(&source);
    drop(app.update_resume(prepared_answer(
        card,
        retried,
        Ok(Some(Box::new(prepared.clone()))),
    )));
    assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(prepared));
    assert!(app.chat_start_began(card));

    // A reply that is not this exact conversation is refused in place too.
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    drop(app.resume_saved_conversation(entry.clone()));
    let (card, attempt) = reopening(&app);
    let mut altered = successor(&entry.session);
    altered.launch.session_id = Some("another-thread".into());
    drop(app.update_resume(prepared_answer(card, attempt, Ok(Some(Box::new(altered))))));
    assert!(app.reopen_failed(card));
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Chat(entry.session)
    );

    // Close removes the failed pane, asking nothing of the service, and
    // it can be reopened again.
    drop(app.update(Message::CloseCard(card)));
    drop(app.update(Message::CommitClose(card)));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert!(!app.reopen_pending(card));
    assert!(!app.chat_ui.transition_pending());
    assert!(
        app.recently_closed
            .iter()
            .any(|(closed, _)| closed.id == card)
    );
}

#[test]
fn preparation_cannot_change_the_saved_thread_account_or_launch() {
    let directory = tempfile::tempdir().unwrap();
    let source = saved(directory.path()).session;
    let mut prepared = source.clone();
    prepared.id = TerminalId::new();
    prepared.proof = None;
    assert!(chat::is_prepared_resume(&source, &prepared));
    for mutation in 0..4 {
        let mut altered = prepared.clone();
        match mutation {
            0 => altered.launch.session_id = Some("another-thread".into()),
            1 => {
                altered
                    .launch
                    .recipe
                    .environment
                    .insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
            }
            2 => altered.launch.recipe.arguments.push("--different".into()),
            _ => altered.launch.provider = Provider::Codex,
        }
        assert!(!chat::is_prepared_resume(&source, &altered));
    }
}

#[test]
fn closed_conversation_resumes_exact_identity_in_its_original_project() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = saved(root.as_path());
    let original = entry.session.clone();
    let _ = app.resume_saved_conversation(entry);
    let card = app.card_state(app.workspace.focused().unwrap()).unwrap();
    let CardKind::Chat(session) = &card.kind else {
        panic!("native conversation")
    };
    assert_ne!(session.id, original.id);
    assert_eq!(session.launch, original.launch);
    assert!(session.proof.is_none());
    assert!(session.terminal.is_none());
    assert_eq!(app.active_workspace.as_deref(), Some(root.as_path()));
    assert_eq!(card.title, "Review peripheral Rust modules");
    // An already-open conversation focuses its original pane instead of
    // creating another provider writer.
    let entry = SavedConversation {
        card: card.id,
        title: card.title.clone(),
        session: session.clone(),
        open: true,
        updated_at_unix_ms: 1,
    };
    let before = app.durable.cards.len();
    let _ = app.resume_saved_conversation(entry);
    assert_eq!(app.durable.cards.len(), before);
}

#[test]
fn a_read_only_reopen_stays_read_only_until_the_conversation_stops() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let checkout = root.join("returned");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.worktree_protections
        .use_fixture_runtime(root.join("runtime"));
    std::fs::create_dir(root.join("runtime")).unwrap();
    let entry = retained(&checkout);
    app.resume_ui.missing.insert(checkout.clone());

    // The picker still offers History while the directory comes back
    // and the provider's Stop receipt is pending.
    std::fs::create_dir(&checkout).unwrap();
    let (card, placed) = app.reopen_after_stop(entry.clone(), true);
    let card = card.unwrap();
    drop(placed);
    assert!(app.reopen_awaits_stop(card));
    assert!(!app.chat_start_began(card));

    drop(app.reopen_once_stopped(card, None));
    let CardKind::Chat(reader) = &app.card_state(card).unwrap().kind else {
        panic!("expected a detached transcript reader");
    };
    let reader = reader.clone();
    assert_ne!(reader.id, entry.session.id);
    assert_eq!(reader.launch, entry.session.launch);
    assert_eq!(
        reader.native_continuity,
        chat::NativeContinuity::ReconnectOnly
    );
    assert!(app.chat_start_began(card));
    app.cards
        .insert(card, CardRuntime::Failed("missing reply".into()));
    assert_eq!(
        app.chat_retry_intent(card, &reader),
        chat::Intent::OpenHistory
    );
}

#[test]
fn a_read_only_stop_waiter_opens_history_when_its_unregistered_checkout_stays_missing() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let checkout = root.join("unregistered-checkout");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let runtime = root.join("runtime");
    std::fs::create_dir(&runtime).unwrap();
    app.worktree_protections.use_fixture_runtime(runtime);
    let entry = retained(&checkout);

    let (card, placed) = app.reopen_after_stop(entry.clone(), true);
    let card = card.expect("History can wait in a missing checkout");
    drop(placed);
    assert_eq!(app.history_workspace(), Some(checkout.as_path()));
    assert!(app.reopen_awaits_stop(card));
    assert!(!app.chat_start_began(card));
    assert!(
        !app.persistent_workspace()
            .cards
            .iter()
            .any(|pane| pane.id == card)
    );
    let CardKind::Chat(reader) = app.card_state(card).unwrap().kind.clone() else {
        panic!("the pending pane should hold its detached transcript reader");
    };
    assert_ne!(reader.id, entry.session.id);
    assert_eq!(reader.launch, entry.session.launch);
    assert!(reader.proof.is_none());
    assert_eq!(
        reader.native_continuity,
        chat::NativeContinuity::ReconnectOnly
    );
    assert_eq!(app.resume_ui.reopening[&card].entry.session, entry.session);

    // Navigating away and opening the same selection still finds the
    // placeholder, including when the picker names the old actor.
    let alternate = root.join("other");
    std::fs::create_dir(&alternate).unwrap();
    assert!(app.select_worktree_checked(alternate, false).0);
    assert!(!app.workspace.order().any(|pane| pane == card));
    let (revealed, task) = app.reveal_conversation_card(card, &entry.session);
    drop(task);
    assert!(revealed);
    assert_eq!(app.history_workspace(), Some(checkout.as_path()));
    assert!(!app.chat_start_began(card));

    drop(app.reopen_once_stopped(card, None));
    assert!(!checkout.exists());
    assert!(!app.reopen_pending(card));
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Chat(reader.clone())
    );
    assert!(app.durable.local_only_cards.contains(&card));
    assert!(app.chat_start_began(card));
    assert_eq!(app.reopen_once_stopped(card, None).units(), 0);
    app.cards
        .insert(card, CardRuntime::Failed("missing reply".into()));
    assert_eq!(
        app.chat_retry_intent(card, &reader),
        chat::Intent::OpenHistory
    );
}

fn saved_chat(app: &Cagents, card: CardId) -> Option<chat::Session> {
    match &app.card_state(card)?.kind {
        CardKind::Chat(session) => Some(session.clone()),
        _ => None,
    }
}

#[test]
fn reselecting_history_after_stop_refusal_preserves_the_actor_and_exact_account() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let checkout = root.join("returned-checkout");
    let runtime = root.join("runtime");
    std::fs::create_dir(&checkout).unwrap();
    std::fs::create_dir(&runtime).unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.worktree_protections.use_fixture_runtime(runtime);
    let original = super::super::chat_ui::tests::live_chat_in(
        &mut app,
        Provider::Claude,
        &checkout,
        Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
    );
    let source = saved_chat(&app, original).unwrap();
    drop(app.update(Message::CloseCard(original)));
    let stop = app.background_close_for_test(original).unwrap();

    let entry = SavedConversation {
        card: original,
        title: "First account's conversation".into(),
        session: source.clone(),
        open: false,
        updated_at_unix_ms: 1,
    };
    let mut other = entry.clone();
    other.card = CardId::new();
    other.session.id = TerminalId::new();
    other.session.launch.recipe.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        root.join("other-account").to_string_lossy().into_owned(),
    );
    let select_history = |app: &mut Cagents, card| {
        app.resume_ui.open = true;
        let generation = app.resume_ui.generation;
        list(app, generation, vec![entry.clone(), other.clone()]);
        app.resume_ui.missing.insert(checkout.clone());
        drop(app.update_resume(Action::Resume(card)));
    };

    // The checkout came back before the user activated the indexed History row.
    select_history(&mut app, entry.card);
    let card = app.workspace.focused().unwrap();
    let reader = saved_chat(&app, card).unwrap();
    assert!(app.reopen_awaits_stop_for_history(card));
    assert!(app.durable.local_only_cards.contains(&card));
    assert!(app.history_workspace().is_none());

    drop(app.update(Message::ChatUi(chat_ui::Action::Retired(
        stop,
        Err("Stop was refused".into()),
    ))));
    assert!(!app.reopen_pending(card));
    assert_eq!(saved_chat(&app, card), Some(reader.clone()));
    assert_eq!(app.refused_close_of(&source), Some(source.id));

    select_history(&mut app, entry.card);
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(saved_chat(&app, card), Some(reader));
    assert_eq!(app.refused_close_of(&source), Some(source.id));

    select_history(&mut app, other.card);
    let other_card = app.workspace.focused().unwrap();
    assert_ne!(other_card, card);
    let other_reader = saved_chat(&app, other_card).unwrap();
    assert_ne!(other_reader.id, other.session.id);
    assert_eq!(other_reader.launch, other.session.launch);
    assert!(app.durable.local_only_cards.contains(&other_card));
    assert_eq!(app.refused_close_of(&source), Some(source.id));

    drop(
        app.update(Message::ChatUi(chat_ui::Action::ReopenRefusedClose(
            source.id,
        ))),
    );
    let reopened = app.workspace.focused().unwrap();
    assert_ne!(reopened, card);
    assert_ne!(reopened, other_card);
    assert_eq!(saved_chat(&app, reopened), Some(source.clone()));
    assert!(app.chat_start_began(reopened));
    assert!(app.refused_close_of(&source).is_none());
}

#[test]
fn a_failed_read_only_stop_waiter_retries_as_a_transcript_reader() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    let kept = crate::model::KeptChatDraft {
        text: "Keep the refused actor's unsent prompt".into(),
        closed_at_unix_ms: unix_millis(),
        ..Default::default()
    };
    Arc::make_mut(&mut app.durable)
        .kept_chat_drafts
        .insert(entry.card, kept.clone());
    let (card, placed) = app.reopen_after_stop(entry.clone(), true);
    let card = card.unwrap();
    drop(placed);
    hold_workspace(&mut app);
    assert_eq!(
        app.reopen_once_stopped(card, Some(entry.session.clone()))
            .units(),
        0
    );

    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.set_workspace_reopening(None);
    drop(app.resume_workspace_resume_actions());
    assert!(app.reopen_failed(card));
    assert!(!app.chat_start_began(card));

    drop(app.retry_reopening(card));
    assert!(!app.reopen_pending(card));
    let CardKind::Chat(reader) = &app.card_state(card).unwrap().kind else {
        panic!("expected the saved transcript reader");
    };
    let reader = reader.clone();
    assert_ne!(reader.id, entry.session.id);
    assert_eq!(reader.launch, entry.session.launch);
    assert!(app.chat_start_began(card));
    assert_eq!(app.durable.kept_chat_drafts.get(&entry.card), Some(&kept));
    assert!(app.held_chat_draft(card).is_none());
    app.cards
        .insert(card, CardRuntime::Failed("missing reply".into()));
    assert_eq!(
        app.chat_retry_intent(card, &reader),
        chat::Intent::OpenHistory
    );
}

#[test]
fn closing_and_reopening_history_leave_the_unsent_prompt_with_the_refused_actor() {
    use super::super::chat_ui::tests::{live_chat_in, write};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let runtime = root.join("runtime");
    let checkout = root.join("checkout");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::create_dir(&checkout).unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.worktree_protections.use_fixture_runtime(runtime);
    let original = live_chat_in(
        &mut app,
        Provider::Claude,
        &checkout,
        Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
    );
    let CardKind::Chat(source) = &app.card_state(original).unwrap().kind else {
        panic!("expected the live conversation");
    };
    let source = source.clone();
    let draft = "Keep this unsent prompt for the running conversation";
    write(&mut app, original, draft);
    drop(app.update(Message::CloseCard(original)));
    let stop = app.background_close_for_test(original).unwrap();
    let kept = app.durable.kept_chat_drafts[&original].clone();
    assert_eq!(kept.text.trim(), draft);

    let entry = SavedConversation {
        card: original,
        title: "Saved chat".into(),
        session: source.clone(),
        open: false,
        updated_at_unix_ms: 1,
    };
    let _ = app.resume_saved_conversation_with_intent(entry.clone(), true);
    let pending = app.workspace.focused().unwrap();
    assert!(app.reopen_awaits_stop_for_history(pending));
    drop(app.update(Message::CloseCard(pending)));
    assert!(!app.reopen_pending(pending));
    assert_eq!(app.durable.kept_chat_drafts.get(&original), Some(&kept));
    assert!(!app.durable.kept_chat_drafts.contains_key(&pending));

    drop(app.update(Message::ChatUi(chat_ui::Action::Retired(
        stop,
        Err("Stop was refused".into()),
    ))));
    assert_eq!(app.refused_close_of(&source), Some(source.id));
    let _ = app.resume_saved_conversation_with_intent(entry, true);
    let history = app.workspace.focused().unwrap();
    assert_ne!(history, pending);
    assert!(app.durable.local_only_cards.contains(&history));
    assert!(app.held_chat_draft(history).is_none());
    assert_eq!(app.durable.kept_chat_drafts.get(&original), Some(&kept));

    drop(
        app.update(Message::ChatUi(chat_ui::Action::ReopenRefusedClose(
            source.id,
        ))),
    );
    let resumed = app.workspace.focused().unwrap();
    let CardKind::Chat(resumed_session) = &app.card_state(resumed).unwrap().kind else {
        panic!("expected the actor's conversation");
    };
    assert_eq!(resumed_session.id, source.id);
    assert_eq!(resumed_session.launch, source.launch);
    assert_eq!(app.held_chat_draft(resumed).map(str::trim), Some(draft));
    assert!(app.held_chat_draft(history).is_none());
}

#[test]
fn a_saved_history_reader_restores_without_taking_the_refused_actor() {
    use super::super::chat_ui::tests::{live_chat_in, write};
    use crate::persistence::{SnapshotBase, StateStore};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let checkout = root.join("checkout");
    let runtime = root.join("runtime");
    std::fs::create_dir(&checkout).unwrap();
    std::fs::create_dir(&runtime).unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.worktree_protections
        .use_fixture_runtime(runtime.clone());
    let original = live_chat_in(
        &mut app,
        Provider::Claude,
        &checkout,
        Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
    );
    let source = saved_chat(&app, original).unwrap();
    let draft = "This draft still belongs to the refused actor";
    write(&mut app, original, draft);
    drop(app.update(Message::CloseCard(original)));
    let stop = app.background_close_for_test(original).unwrap();

    std::fs::remove_dir(&checkout).unwrap();
    let entry = app.kept_chat_entry(original).unwrap();
    drop(app.resume_saved_conversation_with_intent(entry, true));
    let history = app.workspace.focused().unwrap();
    let reader = saved_chat(&app, history).unwrap();
    drop(app.update(Message::ChatUi(chat_ui::Action::Retired(
        stop,
        Err("Stop was refused".into()),
    ))));
    assert_eq!(app.refused_close_of(&source), Some(source.id));

    let snapshot = app.persistent_workspace();
    let database = root.join("history.sqlite");
    let boot = crate::model::BootId::new("fixture-boot");
    let store = StateStore::open(&database, boot.clone()).unwrap();
    store
        .save_workspace(
            &snapshot,
            SnapshotBase {
                workspace: 0,
                cards: &std::collections::BTreeMap::new(),
            },
        )
        .unwrap();
    drop(store);
    drop(app);
    std::fs::create_dir(&checkout).unwrap();

    let store = StateStore::open(&database, boot).unwrap();
    let restored = store.load_workspace(snapshot.id, None).unwrap().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.worktree_protections.use_fixture_runtime(runtime);
    app.workspace = Cagents::rebuild_workspace(&restored);
    app.chat_ui = chat_ui::State::for_workspace(&restored);
    app.durable = Arc::new(restored);

    assert!(!app.awaits_stop(history, &reader));
    let mut other_account = source.clone();
    other_account.id = TerminalId::new();
    other_account.launch.recipe.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        root.join("other-account").to_str().unwrap().to_owned(),
    );
    assert_eq!(app.refused_close_of(&other_account), None);
    assert!(app.awaits_stop(original, &source));
    // The saved Stop may reconcile before the History worker publishes
    // any read-only metadata. It cannot consume the reader's pane.
    drop(app.resume_stopping_chats());
    assert_eq!(app.refused_close_of(&source), Some(source.id));
    assert_eq!(saved_chat(&app, history), Some(reader.clone()));
    drop(app.initialize_runtimes());
    assert!(app.chat_start_began(history));
    assert_eq!(
        app.chat_retry_intent(history, &reader),
        chat::Intent::OpenHistory
    );
    assert_eq!(app.held_chat_draft(history), None);

    drop(
        app.update(Message::ChatUi(chat_ui::Action::ReopenRefusedClose(
            source.id,
        ))),
    );
    let actor = app.workspace.focused().unwrap();
    assert_ne!(actor, history);
    assert_eq!(saved_chat(&app, actor).unwrap().id, source.id);
    assert_eq!(app.held_chat_draft(actor).map(str::trim), Some(draft));
    assert_eq!(saved_chat(&app, history), Some(reader));
}

#[test]
fn reopening_a_stopped_panes_draft_does_not_focus_a_detached_reader() {
    use super::super::chat_ui::tests::{live_chat_in, write};

    for keep_recently_closed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let checkout = root.join("checkout");
        let runtime = root.join("runtime");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::create_dir(&runtime).unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.worktree_protections.use_fixture_runtime(runtime);
        let original = live_chat_in(
            &mut app,
            Provider::Claude,
            &checkout,
            Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
        );
        let draft = "Recover the unsent prompt when the checkout returns";
        write(&mut app, original, draft);
        drop(app.update(Message::CloseCard(original)));
        let stop = app.background_close_for_test(original).unwrap();
        assert_eq!(app.durable.kept_chat_drafts[&original].text.trim(), draft);

        std::fs::remove_dir(&checkout).unwrap();
        let entry = app.kept_chat_entry(original).unwrap();
        drop(app.resume_saved_conversation_with_intent(entry.clone(), true));
        let history = app.workspace.focused().unwrap();
        let reader = saved_chat(&app, history).unwrap();
        assert!(app.reopen_awaits_stop_for_history(history));
        drop(app.update(Message::ChatUi(chat_ui::Action::Retired(stop, Ok(())))));
        assert!(!app.reopen_pending(history));
        assert!(app.chat_only_holds_history(history, &reader));
        assert!(app.held_chat_draft(history).is_none());

        std::fs::create_dir(&checkout).unwrap();
        if !keep_recently_closed {
            app.recently_closed.retain(|(card, _)| card.id != original);
        }
        drop(app.reopen_closed_pane(original));
        let reopened = app.workspace.focused().unwrap();
        assert_ne!(reopened, original);
        assert_ne!(reopened, history);
        assert_eq!(
            app.chat_composer_text(reopened).as_deref().map(str::trim),
            Some(draft)
        );
        assert_eq!(saved_chat(&app, history), Some(reader));
        assert!(app.held_chat_draft(history).is_none());
        assert!(app.kept_chat_entry(original).is_none());
    }
}

#[test]
fn a_picker_row_keeps_its_read_only_promise_when_the_checkout_returns() {
    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().canonicalize().unwrap().join("returned");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.worktree_protections
        .use_fixture_runtime(temp.path().join("runtime"));
    std::fs::create_dir(temp.path().join("runtime")).unwrap();
    app.resume_ui.open = true;
    let entry = saved(&checkout);
    let generation = app.resume_ui.generation;
    list(&mut app, generation, vec![entry.clone()]);
    app.resume_ui.missing.insert(checkout.clone());

    std::fs::create_dir(&checkout).unwrap();
    drop(app.update_resume(Action::Resume(entry.card)));
    let card = app.workspace.focused().unwrap();
    let CardKind::Chat(reader) = &app.card_state(card).unwrap().kind else {
        panic!("expected the saved reader");
    };
    let reader = reader.clone();
    assert_eq!(reader.launch, entry.session.launch);
    assert_ne!(reader.id, entry.session.id);
    assert!(app.chat_start_began(card));
    app.cards
        .insert(card, CardRuntime::Failed("missing reply".into()));
    assert_eq!(
        app.chat_retry_intent(card, &reader),
        chat::Intent::OpenHistory
    );
}

/// Resuming a conversation whose agent ended in an open terminal pane
/// continues it in chat in that pane's place, with the draft the terminal
/// kept, rather than stopping at the ended terminal (#8742). A terminal
/// whose agent may still run keeps the conversation.
#[test]
fn a_conversation_that_ended_in_a_terminal_resumes_in_its_place() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = saved(directory.path());
    let recipe = entry.session.launch.terminal_recipe().unwrap();
    let source = crate::app::terminal_session_with_id(recipe, TerminalId::new());
    drop(app.insert_terminal_card(source, None));
    let terminal = app.workspace.focused().unwrap();
    app.cards.insert(terminal, CardRuntime::Completed);
    app.set_presence(terminal, Exposure::Visible, Residency::Hibernated);
    app.chat_ui = chat_ui::State::with_draft_attachments(
        [(terminal, "unsent".to_owned())].into(),
        Default::default(),
    );

    drop(app.resume_saved_conversation(entry.clone()));
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), [terminal]);

    let CardKind::Terminal(session) = &mut app.card_state_mut(terminal).unwrap().kind else {
        unreachable!();
    };
    session.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    assert_eq!(app.existing_conversation_card(&entry.session, None), None);
    drop(app.resume_saved_conversation(entry.clone()));
    let chat = app.workspace.focused().unwrap();
    assert_ne!(chat, terminal);
    let CardKind::Chat(session) = &app.card_state(chat).unwrap().kind else {
        panic!("the conversation continues in chat");
    };
    assert!(same_conversation(session, &entry.session));
    assert!(app.chat_start_began(chat));
    assert_eq!(
        app.chat_composer_text(chat).as_deref().map(str::trim_end),
        Some("unsent")
    );
    assert_eq!(app.terminal_close_state.completed_release, Some(terminal));
}

/// The ended terminal a resumed conversation leaves behind waits for a close
/// already under way, and says nothing of it: the reader pressed no Close.
#[test]
fn a_resumed_conversations_ended_terminal_closes_in_its_turn() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let other = app.workspace.focused();
    let entry = saved(directory.path());
    let recipe = entry.session.launch.terminal_recipe().unwrap();
    let mut source = crate::app::terminal_session_with_id(recipe, TerminalId::new());
    source.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    drop(app.insert_terminal_card(source, None));
    let terminal = app.workspace.focused().unwrap();
    app.cards.insert(terminal, CardRuntime::Completed);
    app.set_presence(terminal, Exposure::Visible, Residency::Hibernated);
    app.terminal_close_state.completed_release = Some(other.unwrap_or_default());

    drop(app.resume_saved_conversation(entry));
    assert_ne!(app.workspace.focused(), Some(terminal));
    assert!(app.terminal_close_state.queued.contains(terminal));
    assert!(app.status.is_none(), "{:?}", app.status);

    app.terminal_close_state.completed_release = None;
    drop(app.next_queued_card_close());
    assert_eq!(app.terminal_close_state.completed_release, Some(terminal));
}

/// #9751: opening an ended terminal's conversation from Resume chat adopts the
/// terminal's recipe instead of window-seeded overrides and marks the chat to
/// withhold the window's environment.
#[test]
fn resuming_an_ended_terminals_conversation_keeps_its_recipe_and_withholds_window_env() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let thread = "f0e49307-af96-4edd-b23f-60b185fe4fea";
    let terminal_recipe = crate::model::LaunchRecipe {
        program: "codex".into(),
        arguments: vec!["resume".into(), thread.into()],
        working_directory: directory.path().to_path_buf(),
        environment: std::collections::BTreeMap::from([(
            "HOME".into(),
            directory.path().to_string_lossy().into_owned(),
        )]),
        unset_environment: Default::default(),
    };
    let mut source =
        crate::app::terminal_session_with_id(terminal_recipe.clone(), TerminalId::new());
    source.resume_hint = crate::model::agent_recovery::hint_from_launch(&terminal_recipe);
    source.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    drop(app.insert_terminal_card(source, None));
    let terminal = app.workspace.focused().unwrap();
    app.cards.insert(terminal, CardRuntime::Completed);
    app.set_presence(terminal, Exposure::Visible, Residency::Hibernated);

    // Simulate a Resume chat row discovered on disk (`Source::Found`), whose
    // seed picked up a window-only `OPENAI_BASE_URL`.
    let mut seeded_recipe = terminal_recipe.clone();
    seeded_recipe
        .environment
        .insert("OPENAI_BASE_URL".into(), "https://window.example".into());
    let found_entry = SavedConversation {
        card: CardId::new(),
        title: "Codex from terminal".into(),
        session: chat::Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Codex,
                recipe: seeded_recipe,
                session_id: Some(thread.into()),
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: chat::NativeContinuity::ReconnectOnly,
        },
        open: false,
        updated_at_unix_ms: 1,
    };

    drop(app.resume_saved_conversation(found_entry));
    let chat = app.workspace.focused().expect("resumed chat is focused");
    assert_ne!(chat, terminal);
    let CardKind::Chat(session) = &app.card_state(chat).unwrap().kind else {
        panic!("expected a chat card");
    };
    assert_eq!(session.launch.provider, Provider::Codex);
    assert_eq!(session.launch.session_id.as_deref(), Some(thread));
    assert!(
        !session
            .launch
            .recipe
            .environment
            .contains_key("OPENAI_BASE_URL"),
        "ended terminal's recipe must replace window-seeded overrides"
    );
    assert!(
        app.chat_ui.terminal_origin_cards.contains(&chat),
        "chat taking over an ended terminal must withhold window environment"
    );
}

#[test]
fn missing_history_restores_its_indexed_worktree_without_its_terminal() {
    let instance = tempfile::tempdir().unwrap();
    let root = instance.path().canonicalize().unwrap();
    let live = root.join("other");
    let missing = root.join("former");
    let directory = missing.join("nested");
    std::fs::create_dir_all(&live).unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.worktree_protections
        .use_fixture_runtime(root.join("runtime"));
    std::fs::create_dir(root.join("runtime")).unwrap();
    let project = ProjectId::new();
    let mut sidebar = SidebarProject::new(
        project,
        RepositoryId::new(),
        "Other workspace".into(),
        live.clone(),
        Vec::new(),
        Vec::new(),
    );
    sidebar.kind = crate::model::ProjectKind::Folder;
    app.sidebar_model.projects.push(sidebar);
    let channel = app
        .create_channel(
            project,
            "Open in the other workspace".into(),
            crate::model::ChannelTitleSource::Manual,
            None,
        )
        .unwrap();
    drop(app.select_channel(channel));
    assert_eq!(app.durable.active_channel, Some(channel));
    app.known_worktree_roots.insert(missing.clone());
    let entry = saved(&directory);
    let mut terminal_recipe = entry.session.launch.recipe.clone();
    terminal_recipe.arguments.extend([
        Provider::Claude.resume_flag().into(),
        entry.session.launch.session_id.clone().unwrap(),
    ]);
    let terminal = CardId::new();
    Arc::make_mut(&mut app.durable).cards.push(CardState {
        id: terminal,
        generation: 0,
        title: "Terminal in the removed worktree".into(),
        kind: CardKind::Terminal(crate::app::terminal_session_with_id(
            terminal_recipe,
            TerminalId::new(),
        )),
        width_fraction: 0.5,
        existence: Existence::Open,
    });
    assert_eq!(
        app.existing_conversation_card(&entry.session, None),
        Some(terminal),
        "an exact terminal without an observed exit still owns the chat"
    );
    let CardKind::Terminal(session) = &mut app.card_state_mut(terminal).unwrap().kind else {
        unreachable!();
    };
    session.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    app.resume_ui.open = true;
    drop(app.resume_saved_conversation(entry.clone()));
    let history = app.workspace.focused().expect("the history is focused");
    assert_ne!(history, terminal);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), [history]);
    let CardKind::Chat(session) = &app.card_state(history).unwrap().kind else {
        panic!("native history")
    };
    assert_eq!(session.launch, entry.session.launch);
    assert!(!app.resume_ui.open);
    assert_eq!(app.history_workspace(), Some(missing.as_path()));
    assert_eq!(app.durable.active_channel, None);
    assert!(!app.worktree_protections.protects_path(&missing, &missing));
    assert!(app.durable.local_only_cards.contains(&history));

    drop(app.update(Message::NewTerminal));
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), [history]);

    let workspace = app.persistent_workspace();
    assert_eq!(
        workspace.active_worktree.as_deref(),
        Some(missing.as_path())
    );
    let mut reopened = crate::app::tests::context_inspector_test_app(false);
    reopened
        .worktree_protections
        .use_fixture_runtime(root.join("runtime"));
    reopened.durable = workspace;
    drop(reopened.restore_workspace_scope(true, None));
    assert_eq!(reopened.history_workspace(), Some(missing.as_path()));
    assert_eq!(reopened.workspace.order().collect::<Vec<_>>(), [history]);
    assert!(reopened.card_state(terminal).unwrap().existence.is_open());

    let existing = SavedConversation {
        card: history,
        open: true,
        session: match &reopened.card_state(history).unwrap().kind {
            CardKind::Chat(session) => session.clone(),
            _ => panic!("retained native history"),
        },
        ..entry
    };
    assert!(reopened.select_worktree_checked(live, false).0);
    reopened.resume_ui.open = true;
    drop(reopened.resume_saved_conversation(existing));
    assert_eq!(reopened.history_workspace(), Some(missing.as_path()));
    assert_eq!(reopened.workspace.order().collect::<Vec<_>>(), [history]);
    assert!(!reopened.resume_ui.open);
}

#[test]
fn resume_keeps_the_picker_when_the_existing_checkout_refuses_protection() {
    let instance = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let checkout = instance.path().canonicalize().unwrap();
    let exclusive =
        crate::worktree_cleanup::fixture_protection(runtime.path(), &checkout, true).unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.worktree_protections
        .use_fixture_runtime(runtime.path().into());
    app.resume_ui.open = true;
    let before = app.workspace.order().collect::<Vec<_>>();
    let entry = saved(&checkout);
    drop(app.resume_saved_conversation(entry.clone()));
    assert!(app.resume_ui.open);
    assert!(
        app.resume_ui
            .error
            .as_deref()
            .is_some_and(|error| error.contains("This worktree is being removed"))
    );
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), before);
    drop(exclusive);

    drop(app.resume_saved_conversation(entry));
    assert!(!app.resume_ui.open);
    assert_eq!(app.active_workspace.as_deref(), Some(checkout.as_path()));
    assert!(app.workspace.focused().is_some());
}

#[test]
fn resume_footer_remains_inside_short_and_scaled_window_layouts() {
    use iced::advanced::{
        layout,
        widget::{Operation, Tree, operation},
    };
    #[derive(Default)]
    struct Bounds {
        list: Option<iced::Rectangle>,
        cancel: Option<iced::Rectangle>,
    }
    impl Operation for Bounds {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: iced::Rectangle,
            _: iced::Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&widget::Id::new("conversation-resume.results")) {
                self.list = Some(bounds);
            }
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn operation::Focusable,
        ) {
            if id == Some(&widget::Id::new("conversation-resume.cancel")) {
                self.cancel = Some(bounds);
            }
        }
    }
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    for _ in 0..20 {
        app.resume_ui.rows.push(Row::saved(
            saved(std::path::Path::new("/fixture")),
            "Fixture".into(),
            "fixture".into(),
        ));
    }
    app.resume_ui.visible = (0..20).collect();
    let renderer = crate::app::tests::headless_renderer();
    for size in [
        iced::Size::new(1100.0, 900.0),
        iced::Size::new(1100.0, 600.0),
        iced::Size::new(880.0, 480.0),
    ] {
        (app.window_geometry.width, app.window_geometry.height) = (size.width, size.height);
        let mut element = app.resume_dialog().unwrap();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, size),
        );
        let mut bounds = Bounds::default();
        element.as_widget_mut().operate(
            &mut tree,
            iced::advanced::Layout::new(&node),
            &renderer,
            &mut bounds,
        );
        let cancel = bounds.cancel.expect("Cancel remains mounted");
        let list = bounds.list.expect("results viewport remains mounted");
        assert!(list.height > 96.0, "{size:?}: {list:?}");
        assert!(
            list.y + list.height <= cancel.y,
            "list cannot displace footer"
        );
        assert!(
            cancel.y + cancel.height <= size.height,
            "{size:?}: {cancel:?}"
        );
    }
}

/// The panel's height is worked out before it is laid out, from the
/// header's expected height: that must be the height it is laid out at,
/// or the list would start lower or higher than the panel allowed for.
#[test]
fn the_header_is_as_tall_as_the_panel_allows_for() {
    use iced::advanced::{
        layout,
        widget::{Operation, Tree, operation},
    };
    struct List(Option<iced::Rectangle>);
    impl Operation for List {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: iced::Rectangle,
            _: iced::Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&view::results_id()) {
                self.0 = Some(bounds);
            }
        }
    }
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    let root = PathBuf::from("/fixture");
    app.resume_ui.scope = Some(Scope {
        reach: Reach::Project,
        project: "fixture".into(),
        roots: vec![root.clone()],
        worktree: Some(WorktreeScope {
            label: "feature".into(),
            roots: vec![root.join(".worktrees/feature")],
            nested: Vec::new(),
        }),
        ..Scope::default()
    });
    for _ in 0..40 {
        app.resume_ui
            .rows
            .push(Row::saved(saved(&root), "Fixture".into(), "fixture".into()));
    }
    app.resume_ui.visible = (0..40).collect();
    let size = iced::Size::new(1_600.0, 1_000.0);
    (app.window_geometry.width, app.window_geometry.height) = (size.width, size.height);
    let renderer = crate::app::tests::headless_renderer();
    let header = |app: &Cagents| {
        let mut element = app.resume_dialog().unwrap();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, size),
        );
        let mut list = List(None);
        element.as_widget_mut().operate(
            &mut tree,
            iced::advanced::Layout::new(&node),
            &renderer,
            &mut list,
        );
        list.0.expect("the list is mounted").y - (size.height - 720.0) / 2.0
    };
    let with_places = header(&app);
    app.resume_ui.scope = None;
    let without = header(&app);
    assert_eq!(
        (with_places, without),
        (view::header_height(true), view::header_height(false)),
        "the header's height, with and without the places to look"
    );
}

#[test]
fn resume_selection_uses_the_actual_viewport_and_preserves_visible_rows() {
    // Rows are 52 px with 2 px between, inside 8 px: the fourth ends at
    // 8 + 3 * 54 + 52 = 222, and is revealed with the 24 px fade beneath.
    let reveal = |selected, view, current| view::ROWS.reveal(selected, view, 20, current);
    assert_eq!(reveal(3, 160.0, 0.0), 222.0 + 24.0 - 160.0);
    assert_eq!(reveal(3, 420.0, 0.0), 0.0);
    assert_eq!(reveal(0, 160.0, 248.0), 0.0);
    // The last row sits flush with the end: nothing fades past it.
    assert_eq!(reveal(19, 160.0, 248.0), view::ROWS.content(20) - 160.0);
}

/// The keyboard reveals the row it moves to in the frame it moves, from
/// the view the list last reported, so the rows it scrolls to are built.
#[test]
fn the_keyboard_scrolls_the_list_it_builds_to_the_selection() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    let generation = app.resume_ui.generation;
    list(
        &mut app,
        generation,
        (0..600).map(|_| saved(directory.path())).collect(),
    );
    let viewport = 400.0;
    drop(app.update_resume(Action::Scrolled {
        offset: 0.0,
        viewport,
    }));
    for _ in 0..40 {
        press(&mut app, keyboard::key::Named::PageDown);
    }
    let selected = app.resume_ui.selected_index().unwrap();
    assert_eq!(selected, 40 * view::ROWS.page(viewport));
    let scroll = app.resume_ui.results.offset();
    let top = view::ROWS.top(selected);
    assert!(
        top >= scroll && top + view::ROWS.height <= scroll + viewport,
        "row {selected} at {top} is outside {scroll}..{}",
        scroll + viewport
    );
    let built = view::ROWS.built(scroll, viewport, 600);
    assert!(built.contains(&selected), "{built:?}");
    assert!(built.len() < 40, "only the rows near view: {built:?}");
    // A new search starts from the top again.
    drop(app.update_resume(Action::Query("review".into())));
    assert_eq!(app.resume_ui.results.offset(), 0.0);
}

#[test]
fn resume_picker_preserves_the_exact_final_queue_across_a_refusal_and_retry() {
    use super::super::chat_ui::tests::{answer_start, chat_runtime_attempt, fixture_handle};

    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    let old_card = entry.card;
    let source = entry.session.clone();
    let already_returned = chat::QueuedMessage::new("seen".into(), "Review the changes".into());
    let mut unseen = chat::QueuedMessage::new("unseen".into(), "Run the tests".into());
    unseen.attachments = vec![chat::Attachment::file(directory.path().join("notes.txt"))];
    let stale = chat::QueuedMessage::new("stale".into(), "Already processed".into());
    let kept = crate::model::KeptChatDraft {
        text: "Review the changes\nTyped afterwards".into(),
        waiting: vec![stale.clone()],
        restored_queue: Some(crate::model::RestoredQueue {
            source: source.id,
            ids: vec![already_returned.id.clone()],
        }),
        closed_at_unix_ms: unix_millis(),
        ..Default::default()
    };
    Arc::make_mut(&mut app.durable)
        .kept_chat_drafts
        .insert(old_card, kept);
    drop(app.resume_saved_conversation(entry));
    let (card, attempt) = reopening(&app);

    // The old actor's receipt is independent of the failed preparation.
    drop(app.update_resume(Action::Prepared(
        card,
        attempt,
        Err("Could not prepare the successor".into()),
        Some(ReopeningQueue::Retained(exited_queue([
            already_returned,
            unseen.clone(),
        ]))),
    )));
    assert!(app.reopen_failed(card));
    let saved = app.persistent_workspace();
    assert_eq!(saved.kept_chat_drafts[&old_card].waiting, [unseen.clone()]);
    assert_eq!(
        saved.kept_chat_drafts[&old_card].text,
        "Review the changes\nTyped afterwards"
    );

    drop(app.retry_reopening(card));
    let retry = app.resume_ui.reopening[&card].attempt;
    let prepared = successor(&source);
    // A late result from the old attempt cannot overwrite the queue
    // or consume the closed draft.
    drop(app.update_resume(Action::Prepared(
        card,
        attempt,
        Ok(Some(Box::new(prepared.clone()))),
        Some(ReopeningQueue::Retained(exited_queue([stale]))),
    )));
    assert_eq!(
        app.durable.kept_chat_drafts[&old_card].waiting,
        [unseen.clone()]
    );
    // The retry can still use the saved evidence if no receipt arrives.
    drop(app.update_resume(prepared_answer(card, retry, Ok(Some(Box::new(prepared))))));
    assert_eq!(
        app.durable.kept_chat_drafts[&old_card].waiting,
        [unseen.clone()]
    );
    assert!(app.chat_waiting_to_save(card).messages.is_empty());

    let target = chat_runtime_attempt(&app, card);
    let handle = fixture_handle(&app, card, source.launch.session_id.as_deref());
    answer_start(&mut app, target, Ok(handle));
    answer_queue_scope(&mut app, card, Some([7; 32]));
    assert_eq!(
        app.chat_composer_text(card).unwrap().trim(),
        "Run the tests\nReview the changes\nTyped afterwards"
    );
    let saved = app.persistent_workspace();
    assert_eq!(saved.chat_draft_attachments[&card], unseen.attachments);
    assert!(saved.chat_waiting_messages[&card].messages.is_empty());
}

#[test]
fn a_pane_closed_while_reopening_takes_nothing_from_a_late_answer() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    let kept = crate::model::KeptChatDraft {
        text: "Unsent question".into(),
        closed_at_unix_ms: unix_millis(),
        ..Default::default()
    };
    Arc::make_mut(&mut app.durable)
        .kept_chat_drafts
        .insert(entry.card, kept);
    drop(app.resume_saved_conversation(entry.clone()));
    let (card, attempt) = reopening(&app);
    drop(app.update(Message::CloseCard(card)));
    drop(app.update(Message::CommitClose(card)));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert!(!app.reopen_pending(card));
    // Its close asked nothing of the service: nothing closes, and no
    // start is left to give up.
    assert!(!app.chat_ui.transition_pending());

    let late_queue = Some(ReopeningQueue::Retained(exited_queue([
        chat::QueuedMessage::new("late".into(), "Held text".into()),
    ])));
    drop(app.update_resume(Action::Prepared(
        card,
        attempt,
        Ok(Some(Box::new(successor(&entry.session)))),
        late_queue,
    )));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert!(!app.chat_start_began(card));
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Chat(entry.session.clone())
    );
    assert!(
        app.durable
            .cards
            .iter()
            .all(|card| !card.existence.is_open())
    );
    // It can be reopened again, with the draft its first pane kept.
    assert!(
        app.recently_closed
            .iter()
            .any(|(closed, _)| closed.id == card)
    );
    assert_eq!(app.durable.kept_chat_drafts[&card].text, "Unsent question");
    assert!(app.durable.kept_chat_drafts[&card].waiting.is_empty());
    drop(app.reopen_closed_pane(card));
    let (reopened, attempt) = reopening(&app);
    assert_ne!(reopened, card);
    drop(app.update_resume(prepared_answer(
        reopened,
        attempt,
        Ok(Some(Box::new(successor(&entry.session)))),
    )));
    assert_eq!(
        app.chat_composer_text(reopened)
            .as_deref()
            .map(str::trim_end),
        Some("Unsent question")
    );
}

#[test]
fn a_pane_given_another_conversation_while_reopening_keeps_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    drop(app.resume_saved_conversation(entry.clone()));
    let (card, attempt) = reopening(&app);
    let other = saved(directory.path()).session;
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(other.clone());
    drop(app.update_resume(prepared_answer(
        card,
        attempt,
        Ok(Some(Box::new(successor(&entry.session)))),
    )));
    assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(other));
    assert!(!app.reopen_pending(card));
    assert!(!app.chat_start_began(card));
}

#[test]
fn preparation_rechecks_a_conversation_opened_while_waiting() {
    use super::super::chat_ui::tests::{answer_start, chat_runtime_attempt, fixture_handle, write};

    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    // The conversation the daemon will answer with is opened in another
    // pane while the reopen waits.
    let entry = retained(directory.path());
    let source = entry.card;
    let seen = chat::QueuedMessage::new("seen".into(), "Unsent question".into());
    let mut unseen = chat::QueuedMessage::new("unseen".into(), "Held text".into());
    unseen.attachments = vec![chat::Attachment::file(directory.path().join("notes.txt"))];
    let still_held = chat::QueuedMessage::new("current-provider".into(), "Held text".into());
    let kept = crate::model::KeptChatDraft {
        text: "Unsent question".into(),
        restored_queue: Some(crate::model::RestoredQueue {
            source: entry.session.id,
            ids: vec![seen.id.clone()],
        }),
        closed_at_unix_ms: unix_millis(),
        ..Default::default()
    };
    closed_with(&mut app, &entry, "");
    Arc::make_mut(&mut app.durable)
        .kept_chat_drafts
        .insert(source, kept);
    let prepared = successor(&entry.session);
    drop(app.resume_saved_conversation(entry.clone()));
    let (card, attempt) = reopening(&app);
    let (existing, _) =
        app.insert_resumed_chat_card(prepared.clone(), None, None, None, None, false);
    assert_ne!(card, existing);
    let target = chat_runtime_attempt(&app, existing);
    let handle = fixture_handle(&app, existing, prepared.launch.session_id.as_deref());
    answer_start(&mut app, target, Ok(handle.clone()));
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.queued_messages = vec![still_held.clone()];
    handle.publish_snapshot_for_test(snapshot);
    write(&mut app, existing, "Already working here");
    let queue = exited_queue([seen, unseen.clone()]);
    let receipt = Action::Prepared(
        card,
        attempt,
        Ok(Some(Box::new(prepared.clone()))),
        Some(ReopeningQueue::Retained(queue.clone())),
    );
    drop(app.update_resume(receipt.clone()));
    drop(app.update_resume(receipt));
    answer_queue_scope(&mut app, existing, Some([7; 32]));
    // The placeholder gives way to the pane already holding it, and its
    // close stops nothing that pane holds.
    assert!(!app.chat_start_began(card));
    drop(app.update(Message::CommitClose(card)));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert!(!app.reopen_pending(card));
    assert!(app.card_state(existing).unwrap().existence.is_open());
    assert!(!app.chat_start_began(card));
    assert!(!app.chat_close_owned(existing));
    // The placeholder was never the conversation's pane: there is nothing
    // of it to reopen, and it keeps no draft of its own.
    assert!(
        app.recently_closed
            .iter()
            .all(|(closed, _)| closed.id != card)
    );
    assert!(!app.durable.kept_chat_drafts.contains_key(&card));
    let saved = app.persistent_workspace();
    assert!(saved.kept_chat_drafts[&source].waiting.is_empty());
    assert_eq!(
        saved.kept_chat_drafts[&source]
            .restored_queue
            .as_ref()
            .unwrap()
            .ids,
        ["seen", "unseen"]
    );

    // A second independently admitted preparation can replay the same
    // exact receipt after the first placeholder has already gone.
    drop(app.reopen_before_preparation(entry, false));
    let (repeated, attempt) = reopening(&app);
    drop(app.update_resume(Action::Prepared(
        repeated,
        attempt,
        Ok(Some(Box::new(prepared))),
        Some(ReopeningQueue::Retained(queue)),
    )));
    drop(app.update(Message::CommitClose(repeated)));
    assert_eq!(app.chat_waiting_to_save(existing).messages, [still_held]);
    // The person asked for this chat, so what they had not sent in it is in
    // the pane they were taken to, once and in the order it was written.
    assert_eq!(
        app.chat_composer_text(existing).unwrap().trim(),
        "Unsent question\nHeld text\nAlready working here"
    );
    assert_eq!(
        app.persistent_workspace().chat_draft_attachments[&existing],
        unseen.attachments
    );
    assert!(app.durable.kept_chat_drafts[&source].text.is_empty());
}

#[test]
fn a_terminal_winner_keeps_the_queue_reachable_after_close() {
    use super::super::chat_ui::tests::{answer_start, chat_runtime_attempt, fixture_handle};

    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let template = app.workspace.focused().unwrap();
    let CardKind::Terminal(mut opened) = app.card_state(template).unwrap().kind.clone() else {
        panic!("the fixture started with a terminal");
    };
    let entry = retained(directory.path());
    let old_card = entry.card;
    let source = entry.session.clone();
    drop(app.resume_saved_conversation(entry));
    let (card, attempt) = reopening(&app);

    // This terminal acquired the exact conversation while preparation
    // was in flight. The replay must never become part of its input.
    let recipe = source.launch.terminal_recipe().unwrap();
    opened.id = TerminalId::new();
    opened.launch = recipe.clone();
    opened.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
        recipe,
        last_exit: Some(crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        }),
    };
    drop(app.insert_terminal_card(opened.clone(), None));
    let terminal = app.workspace.focused().unwrap();
    app.cards.insert(terminal, CardRuntime::Completed);
    let queued = chat::QueuedMessage::new("late".into(), "Return to the queue".into());
    let prepared = successor(&source);
    drop(app.update_resume(Action::Prepared(
        card,
        attempt,
        Ok(Some(Box::new(prepared.clone()))),
        Some(ReopeningQueue::Retained(exited_queue([queued.clone()]))),
    )));
    assert!(app.reopen_failed(card));
    assert!(app.held_chat_draft(terminal).is_none());
    assert_eq!(
        app.persistent_workspace().kept_chat_drafts[&old_card].waiting,
        [queued]
    );

    drop(app.update(Message::CloseCard(terminal)));
    drop(app.update(Message::CompletedTerminalClosed {
        card: terminal,
        session: Box::new(opened),
        allow_active: true,
        result: Ok(Box::new(
            super::super::terminal_close::CompletedCloseOutcome::Closed,
        )),
    }));
    drop(app.update(Message::CommitClose(terminal)));
    assert!(!app.card_state(terminal).unwrap().existence.is_open());
    drop(app.retry_reopening(card));
    let retry = app.resume_ui.reopening[&card].attempt;
    drop(app.update_resume(prepared_answer(card, retry, Ok(Some(Box::new(prepared))))));
    let target = chat_runtime_attempt(&app, card);
    let handle = fixture_handle(&app, card, source.launch.session_id.as_deref());
    answer_start(&mut app, target, Ok(handle));
    answer_queue_scope(&mut app, card, Some([7; 32]));
    assert_eq!(
        app.chat_composer_text(card).unwrap().trim(),
        "Return to the queue"
    );
    assert!(app.durable.kept_chat_drafts[&old_card].waiting.is_empty());
}

#[test]
fn ordinary_resume_recovers_the_confirmed_queue_of_a_previous_pane_after_restart() {
    use super::super::chat_ui::tests::{answer_start, chat_runtime_attempt, fixture_handle, write};

    let directory = tempfile::tempdir().unwrap();
    let mut source = retained(directory.path());
    let final_thread = source.session.launch.session_id.clone();
    source.session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    // A remote provider path need not exist on this desktop. Only the
    // capture received on the daemon connection can identify the account.
    let remote_home = directory.path().join("remote-only-account");
    source
        .session
        .launch
        .recipe
        .unset_environment
        .remove("CLAUDE_CONFIG_DIR");
    source.session.launch.recipe.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        remote_home.to_string_lossy().into_owned(),
    );
    assert!(!remote_home.exists());

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let kept = crate::model::KeptChatDraft {
        text: "The old draft stays separate".into(),
        closed_at_unix_ms: unix_millis(),
        ..Default::default()
    };
    Arc::make_mut(&mut app.durable)
        .kept_chat_drafts
        .insert(source.card, kept);
    let mut queued = chat::QueuedMessage::new("exact".into(), "Recover the queued prompt".into());
    queued.attachments = vec![chat::Attachment::file(directory.path().join("notes.txt"))];
    assert!(app.keep_reopened_queue(
        source.card,
        &source.session,
        &exited_queue([queued.clone()]),
    ));

    assert!(!app.has_attested_queue_candidate(&source.session));
    let mut current = successor(&source.session);
    current.launch.session_id = final_thread;
    let (winner, _) = app.insert_resumed_chat_card(current.clone(), None, None, None, None, false);
    let target = chat_runtime_attempt(&app, winner);
    let handle = fixture_handle(&app, winner, current.launch.session_id.as_deref());
    answer_start(&mut app, target, Ok(handle));
    write(&mut app, winner, "The winning draft");

    let durable = app.persistent_workspace();
    let boot = crate::model::BootId::new("fixture-boot");
    let path = directory.path().join("state.sqlite3");
    let store = crate::persistence::StateStore::open(&path, boot.clone()).unwrap();
    store
        .save_workspace(
            &durable,
            crate::persistence::SnapshotBase {
                workspace: 0,
                cards: &std::collections::BTreeMap::new(),
            },
        )
        .unwrap();
    drop(store);
    drop(app);

    let store = crate::persistence::StateStore::open(&path, boot).unwrap();
    let read = store.load_workspace(durable.id, None).unwrap().unwrap();
    let latest = |card| {
        store
            .saved_conversations()
            .unwrap()
            .into_iter()
            .find(|entry| entry.card == card)
            .unwrap()
    };
    let current = latest(winner);
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace = Cagents::rebuild_workspace(&read);
    app.chat_ui = chat_ui::State::for_workspace(&read);
    app.durable = Arc::new(read);
    assert!(app.resume_ui.reopening.is_empty());

    drop(app.open_placed_chat(winner, current.session.clone()));
    let target = chat_runtime_attempt(&app, winner);
    let handle = fixture_handle(&app, winner, current.session.launch.session_id.as_deref());
    answer_start(&mut app, target, Ok(handle));
    // The live recipient captured a different account inode even though
    // its saved recipe still spells the same account path.
    drop(app.resume_saved_conversation(current.clone()));
    answer_queue_scope(&mut app, winner, Some([9; 32]));
    assert_eq!(
        app.chat_composer_text(winner).unwrap().trim(),
        "The winning draft"
    );
    assert_eq!(
        app.durable.kept_chat_drafts[&source.card].waiting,
        [queued.clone()]
    );
    // A reply for an earlier attempt cannot apply while the next checks.
    drop(app.resume_saved_conversation(current.clone()));
    let stale = app.resume_ui.queue_queries[&winner];
    let CardKind::Chat(expected) = app.card_state(winner).unwrap().kind.clone() else {
        panic!("the winner is a native chat");
    };
    drop(app.resume_saved_conversation(current.clone()));
    drop(app.update_resume(Action::QueueRecipientScope(
        winner,
        stale,
        Box::new(expected),
        Some([7; 32]),
        Vec::new(),
    )));
    assert_eq!(
        app.chat_composer_text(winner).unwrap().trim(),
        "The winning draft"
    );
    answer_queue_scope(&mut app, winner, Some([7; 32]));
    drop(app.resume_saved_conversation(current));
    assert_eq!(
        app.chat_composer_text(winner).unwrap().trim(),
        "Recover the queued prompt\nThe winning draft"
    );
    let saved = app.persistent_workspace();
    assert_eq!(saved.chat_draft_attachments[&winner], queued.attachments);
    let kept = &saved.kept_chat_drafts[&source.card];
    assert_eq!(kept.text, "The old draft stays separate");
    assert!(kept.waiting.is_empty());
    assert!(kept.confirmed_waiting.is_none());
    assert_eq!(kept.restored_queue.as_ref().unwrap().ids, ["exact"]);
}

#[test]
fn an_unattested_queue_has_its_own_recovery_entry_even_with_an_open_conversation() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    let queued = chat::QueuedMessage::new("archived".into(), "Review the saved change".into());
    assert!(app.keep_reopened_queue(
        entry.card,
        &entry.session,
        &chat::ExitedQueue {
            messages: vec![queued],
            account_scope: None,
            confirmed_session: entry.session.launch.session_id.clone(),
        },
    ));
    let current = successor(&entry.session);
    let (winner, _) = app.insert_resumed_chat_card(current.clone(), None, None, None, None, false);
    let mut visible_history = None;
    let mut winner_row = entry.clone();
    winner_row.card = winner;
    winner_row.session = current;
    winner_row.open = true;
    index(
        Ok(vec![winner_row, entry.clone()]),
        &HashSet::from([entry.card]),
        Vec::new(),
        Histories::Local(Default::default(), None),
        Vec::new(),
        &AtomicBool::new(false),
        |progress| {
            if let Progress::Saved { entries, .. } = progress {
                visible_history = Some(entries);
            }
            false
        },
    );
    let entry = visible_history
        .unwrap()
        .into_iter()
        .map(|(entry, _)| entry)
        .find(|candidate| candidate.card == entry.card)
        .expect("the original recovery entry is listed separately");
    drop(app.resume_saved_conversation(entry.clone()));
    let recovered = app.workspace.focused().unwrap();
    assert_ne!(recovered, winner);
    assert_eq!(
        app.chat_composer_text(recovered).unwrap().trim(),
        "Review the saved change"
    );
    assert!(
        matches!(&app.card_state(recovered).unwrap().kind, CardKind::Chat(session) if session.is_unstarted())
    );
    assert!(!app.chat_start_began(recovered));
    let origin = &app.durable.kept_chat_drafts[&entry.card];
    assert!(origin.is_empty());
    assert_eq!(origin.restored_queue.as_ref().unwrap().ids, ["archived"]);
}

#[test]
fn recovering_an_inert_queue_checkpoints_the_exact_origin_across_reload() {
    use super::super::chat_ui::tests::{
        answer_start, chat_runtime_attempt, dismiss_restored_queue_notice, fixture_handle,
    };

    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    let cards = &mut Arc::make_mut(&mut app.durable).cards;
    cards.push(CardState {
        id: entry.card,
        generation: 0,
        title: entry.title.clone(),
        width_fraction: 0.5,
        existence: Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: unix_millis(),
                reason: None,
            },
        },
        kind: CardKind::Chat(entry.session.clone()),
    });
    let mut first = chat::QueuedMessage::new("held-1".into(), "Review the saved change".into());
    first.attachments = vec![chat::Attachment::file(directory.path().join("old.txt"))];
    let second = chat::QueuedMessage::new("held-2".into(), "Keep this follow-up".into());
    let receipt = Arc::new(chat::ExitedQueue {
        messages: vec![first.clone(), second],
        account_scope: None,
        confirmed_session: entry.session.launch.session_id.clone(),
    });
    let key = chat_ui::completed_queue_key(entry.session.id, &receipt.messages).unwrap();
    assert!(app.keep_reopened_queue(entry.card, &entry.session, &receipt));
    drop(app.resume_saved_conversation(entry.clone()));
    let inert = app.workspace.focused().unwrap();
    dismiss_restored_queue_notice(&mut app, inert);

    assert_eq!(
        app.durable.returned_chat_queues[&entry.card][&key],
        Some(inert)
    );
    // The record of returning it ages out with the entry it is kept on.
    let drafts = &mut Arc::make_mut(&mut app.durable).kept_chat_drafts;
    let kept = drafts
        .get_mut(&entry.card)
        .expect("the returned queue leaves its receipt");
    kept.closed_at_unix_ms -= crate::model::KeptChatDraft::RETENTION_MS + 1;
    let snapshot = app.persistent_workspace();
    let boot = crate::model::BootId::new("fixture-boot");
    let path = directory.path().join("state.sqlite3");
    let store = crate::persistence::StateStore::open(&path, boot.clone()).unwrap();
    store
        .save_workspace(
            &snapshot,
            crate::persistence::SnapshotBase {
                workspace: 0,
                cards: &std::collections::BTreeMap::new(),
            },
        )
        .unwrap();
    drop(store);
    drop(app);

    let store = crate::persistence::StateStore::open(&path, boot).unwrap();
    let read = store.load_workspace(snapshot.id, None).unwrap().unwrap();
    assert!(!read.kept_chat_drafts.contains_key(&entry.card));
    assert_eq!(read.returned_chat_queues[&entry.card][&key], None);
    let original = store
        .saved_conversations()
        .unwrap()
        .into_iter()
        .find(|row| row.card == entry.card)
        .expect("the original named history remains available");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace = Cagents::rebuild_workspace(&read);
    app.chat_ui = chat_ui::State::for_workspace(&read);
    app.durable = Arc::new(read);
    let CardKind::Chat(inert_session) = app.card_state(inert).unwrap().kind.clone() else {
        panic!("the saved recovery is an inert chat");
    };
    assert!(inert_session.is_unstarted());
    drop(app.open_placed_chat(inert, inert_session));
    assert_eq!(
        app.chat_composer_text(inert).unwrap().trim(),
        "Review the saved change\nKeep this follow-up"
    );

    let prepared = successor(&original.session);
    let named = original.session.launch.session_id.clone();
    drop(app.resume_saved_conversation(original));
    let (current, attempt) = reopening(&app);
    drop(app.update_resume(Action::Prepared(
        current,
        attempt,
        Ok(Some(Box::new(prepared))),
        Some(ReopeningQueue::Retained(receipt)),
    )));
    let target = chat_runtime_attempt(&app, current);
    let handle = fixture_handle(&app, current, named.as_deref());
    answer_start(&mut app, target, Ok(handle));
    assert!(app.chat_composer_text(current).unwrap().trim().is_empty());
    let saved = app.persistent_workspace();
    assert_eq!(saved.chat_draft_attachments[&inert], first.attachments);
    assert!(!saved.chat_draft_attachments.contains_key(&current));
    assert_eq!(saved.chat_drafts[&inert].lines().count(), 2);
    assert!(!saved.kept_chat_drafts.contains_key(&entry.card));
    assert_eq!(saved.returned_chat_queues[&entry.card].len(), 1);
}

#[test]
fn direct_history_resume_starts_an_ordinary_successor_when_the_local_daemon_is_stopped() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::net::UnixListener;

    for (case, stale_socket, held_lease, local, starts) in [
        ("missing socket", false, false, true, true),
        ("refused socket", true, false, true, true),
        ("shutdown lease", true, true, true, false),
        ("remote socket", false, false, false, false),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let paths = crate::daemon::RuntimePaths {
            directory: directory.path().into(),
            socket: directory.path().join("daemon.sock"),
            lock: directory.path().join("cagentsd.lock"),
        };
        if stale_socket {
            drop(UnixListener::bind(&paths.socket).unwrap());
        }
        let _lease = held_lease.then(|| {
            let file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&paths.lock)
                .unwrap();
            file.lock().unwrap();
            file
        });

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = saved(directory.path());
        let source = entry.session.clone();
        let (writer, _) = SessionRuntime::open(
            directory.path().join("resume.sqlite3"),
            crate::model::BootId::new("stopped-history-daemon"),
        )
        .unwrap();
        app.session = Some(writer);
        drop(app.resume_saved_conversation(entry));
        let (card, _) = reopening(&app);
        assert!(app.resume_ui.reopening[&card].direct_history);

        let task = app.prepare_reopening_at(
            card,
            move || Ok((paths.socket.clone(), local.then_some(paths))),
            |_| panic!("a different boot cannot have a local receipt"),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut output = iced::runtime::task::into_stream(task).unwrap();
        let message = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), output.next())
                .await
                .unwrap()
                .unwrap()
        });
        let iced::runtime::Action::Output(cosmic::Action::App(Message::ResumeConversation(action))) =
            message
        else {
            panic!("expected the result of the stopped-daemon lookup");
        };
        drop(app.update_resume(action));
        if starts {
            assert!(app.chat_start_began(card), "{case}");
            let CardKind::Chat(successor) = &app.card_state(card).unwrap().kind else {
                panic!("{case}: expected the ordinary history successor");
            };
            assert_ne!(successor.id, source.id, "{case}");
            assert_eq!(successor.launch, source.launch, "{case}");
            assert!(successor.proof.is_none(), "{case}");
        } else {
            assert!(app.reopen_failed(card), "{case}");
            assert!(!app.chat_start_began(card), "{case}");
        }
    }
}

/// Reopening a chat whose agent the service may still hold starts a stopped
/// service on this computer. A device's service isn't this one's to start.
#[test]
fn a_kept_chat_reopened_while_the_local_service_is_stopped_starts_it() {
    for local in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let paths = crate::daemon::RuntimePaths {
            directory: directory.path().into(),
            socket: directory.path().join("daemon.sock"),
            lock: directory.path().join("cagentsd.lock"),
        };
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.resume_saved_conversation(retained(directory.path())));
        let (card, _) = reopening(&app);
        assert!(!app.resume_ui.reopening[&card].direct_history);

        let (asked, started) = std::sync::mpsc::channel();
        let expected = paths.socket.clone();
        let task = app.prepare_reopening_at(
            card,
            move || Ok((paths.socket.clone(), local.then_some(paths))),
            move |socket| {
                asked.send(socket.to_path_buf()).unwrap();
                Err("The service did not start".into())
            },
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut output = iced::runtime::task::into_stream(task).unwrap();
        let message = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), output.next())
                .await
                .unwrap()
                .unwrap()
        });
        let iced::runtime::Action::Output(cosmic::Action::App(Message::ResumeConversation(action))) =
            message
        else {
            panic!("expected the result of the preparation");
        };
        drop(app.update_resume(action));
        assert_eq!(started.try_recv().ok(), local.then_some(expected));
        assert!(app.reopen_failed(card));
        if !local {
            assert!(matches!(app.cards.get(&card),
                Some(CardRuntime::Failed(failure))
                    if failure.message()
                        == "The background service isn't running, or isn't ready to answer yet."));
        }
        assert!(!app.chat_start_began(card));
    }
}

#[test]
fn direct_history_reads_the_exact_receipt_from_a_same_boot_successor() {
    use crate::terminal::ipc::{
        ClientEnvelope, ClientRequest, ExitedQueuePage, PROTOCOL_VERSION, ProtocolError,
        ProtocolErrorCode, ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
    };
    use std::os::unix::net::UnixStream;

    for legacy in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let paths = crate::daemon::RuntimePaths {
            directory: directory.path().into(),
            socket: directory.path().join("daemon.sock"),
            lock: directory.path().join("cagentsd.lock"),
        };
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut entry = saved(directory.path());
        let boot = crate::daemon::read_boot_id().unwrap();
        entry.session.proof.as_mut().unwrap().boot_id = boot.clone();
        let source = entry.session.clone();
        let (writer, _) =
            SessionRuntime::open(directory.path().join("history.sqlite3"), boot.clone()).unwrap();
        app.session = Some(writer);
        drop(app.resume_saved_conversation(entry));
        let (card, _) = reopening(&app);

        let (window, mut daemon) = UnixStream::pair().unwrap();
        daemon
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let queue = exited_queue([chat::QueuedMessage::new(
            "held".into(),
            "Unsent text".into(),
        )]);
        let bytes = postcard::to_stdvec(&*queue).unwrap();
        let peer = std::thread::spawn(move || {
            let proof = crate::model::HostSessionProof {
                host_session_id: "successor".into(),
                boot_id: boot,
                host_incarnation: "new-incarnation".into(),
            };
            let response = |id, message| ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(id),
                proof: proof.clone(),
                message,
            };
            let hello: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            assert!(matches!(hello.request, ClientRequest::Connect { .. }));
            write_frame(
                &mut daemon,
                &response(
                    hello.request_id,
                    ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: vec![],
                        },
                    },
                ),
            )
            .unwrap();
            let request: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            assert_eq!(request.proof.as_ref(), Some(&proof));
            assert_eq!(
                request.request,
                ClientRequest::ChatReadExitedQueue {
                    source: source.clone(),
                    execution: None,
                }
            );
            let reply = if legacy {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::ProofMismatch,
                    "old owner's proof",
                    false,
                ))
            } else {
                ServerMessage::Response {
                    response: ServerResponse::ChatExitedQueue {
                        source: source.id,
                        queued: Some(ExitedQueuePage {
                            receipt: uuid::Uuid::new_v4(),
                            total: bytes.len() as u32,
                            offset: 0,
                            bytes,
                        }),
                    },
                }
            };
            write_frame(&mut daemon, &response(request.request_id, reply)).unwrap();
        });
        let socket = paths.socket.clone();
        let task = app.prepare_reopening_at(
            card,
            move || Ok((paths.socket.clone(), Some(paths))),
            move |expected_socket| {
                assert_eq!(expected_socket, socket.as_path());
                crate::control::ControlClient::from_stream(window).map_err(|e| e.to_string())
            },
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut output = iced::runtime::task::into_stream(task).unwrap();
        let message = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), output.next())
                .await
                .unwrap()
                .unwrap()
        });
        let iced::runtime::Action::Output(cosmic::Action::App(Message::ResumeConversation(
            Action::Prepared(preparing, _, result, recovered),
        ))) = message
        else {
            panic!("expected History preparation");
        };
        assert_eq!(preparing, card);
        assert!(result.unwrap().is_some());
        assert_eq!(
            recovered.map(|receipt| receipt.receipt().clone()),
            (!legacy).then_some((*queue).clone())
        );
        peer.join().unwrap();
    }
}

#[test]
fn direct_history_queue_releases_from_the_original_row_after_escrow_reload() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("direct-history.sqlite3");
    let boot = crate::model::BootId::new("direct-history");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let mut entry = retained(directory.path());
    entry.session.native_continuity = chat::NativeContinuity::ReconnectOnly;
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(CardState {
        id: entry.card,
        generation: 0,
        title: entry.title.clone(),
        width_fraction: 0.5,
        existence: Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: unix_millis(),
                reason: None,
            },
        },
        kind: CardKind::Chat(entry.session.clone()),
    });
    durable.kept_chat_drafts.insert(
        entry.card,
        crate::model::KeptChatDraft {
            text: "An earlier queued message".into(),
            restored_queue: Some(crate::model::RestoredQueue {
                source: entry.session.id,
                ids: vec!["first".into()],
            }),
            closed_at_unix_ms: unix_millis(),
            ..Default::default()
        },
    );
    let (writer, _) = SessionRuntime::open(&path, boot).unwrap();
    app.session = Some(writer);
    let first = chat::QueuedMessage::new("first".into(), "An earlier queued message".into());
    let last = chat::QueuedMessage::new("last".into(), "The unseen queued message".into());
    let receipt = exited_queue([first, last.clone()]);
    let key = chat_ui::completed_queue_key(entry.session.id, &receipt.messages).unwrap();
    drop(app.resume_saved_conversation(entry.clone()));
    let (placeholder, attempt) = reopening(&app);
    assert!(app.resume_ui.reopening[&placeholder].direct_history);
    let failed = app.update_resume(Action::Prepared(
        placeholder,
        attempt,
        Err("Preparation was refused".into()),
        Some(ReopeningQueue::Direct(receipt)),
    ));
    assert_eq!(failed.units(), 0, "kept escrow cannot release the archive");
    app.forget_reopening(placeholder);
    app.persist();
    let writer = app.session.take().unwrap();
    writer.flush(Duration::from_secs(10)).unwrap();
    let store = writer.operation_store();
    let saved = store.load_workspace(app.durable.id, None).unwrap().unwrap();
    assert!(!store.has_returned_chat_queue(entry.card, key).unwrap());
    assert_eq!(saved.kept_chat_drafts[&entry.card].waiting, [last]);
    assert!(!saved.kept_chat_drafts.contains_key(&placeholder));
    drop(app);

    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace = Cagents::rebuild_workspace(&saved);
    app.chat_ui = chat_ui::State::for_workspace(&saved);
    app.durable = Arc::new(saved);
    app.session = Some(writer);
    let release = app.direct_queue_release(entry.card).unwrap();
    assert_eq!(release.source, entry.session);
    assert_eq!(release.ids, ["first", "last"]);
    assert_eq!(release.key, key);
    let unrelated = CardId::new();
    assert_eq!(
        app.release_saved_direct_queue(unrelated, Some(release))
            .units(),
        0
    );

    // The background lookup found no returned checkpoint. Select the
    // escrow as the pager would after that lookup.
    let task = app.resume_saved_conversation_checked(entry.clone(), false);
    let recipient = app.workspace.focused().unwrap();
    assert_ne!(recipient, entry.card);
    assert!(task.units() > 0);
    drop(task);
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(10))
        .unwrap();
    assert!(store.has_returned_chat_queue(entry.card, key).unwrap());
    assert!(!store.has_returned_chat_queue(recipient, key).unwrap());
    let saved = store.load_workspace(app.durable.id, None).unwrap().unwrap();
    assert_eq!(
        saved.chat_drafts[&recipient].trim(),
        "The unseen queued message\nAn earlier queued message",
    );
}

#[test]
fn resume_preserves_an_independent_draft_beside_an_already_returned_queue() {
    use super::super::chat_ui::tests::{answer_start, chat_runtime_attempt, fixture_handle};

    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    let fingerprint = chat::exited_queue_fingerprint(["one"]);
    let file = chat::Attachment::file(directory.path().join("typed.txt"));
    Arc::make_mut(&mut app.durable).kept_chat_drafts.insert(
        entry.card,
        crate::model::KeptChatDraft {
            text: "independently typed".into(),
            attachments: vec![file.clone()],
            waiting: vec![chat::QueuedMessage::new(
                "one".into(),
                "already returned".into(),
            )],
            confirmed_waiting: Some(Box::new(crate::model::ConfirmedQueueSource {
                source: entry.session.clone(),
                account_scope: None,
                confirmed_session: entry.session.launch.session_id.clone(),
                fingerprint: Some(fingerprint),
                direct_queue_ids: None,
            })),
            closed_at_unix_ms: unix_millis(),
            ..Default::default()
        },
    );

    // An older window still holds the escrow. The selected row's
    // asynchronous store check has just confirmed it was returned.
    let attempt = 1;
    app.resume_ui.queued_draft_check = Some(attempt);
    app.resume_ui.loading = true;
    drop(app.update_resume(Action::QueuedDraftChecked(
        attempt,
        Box::new(entry.clone()),
        Some((entry.session.id, fingerprint)),
        false,
    )));
    let (card, attempt) = reopening(&app);
    drop(app.update_resume(Action::Prepared(
        card,
        attempt,
        Ok(Some(Box::new(successor(&entry.session)))),
        None,
    )));
    let target = chat_runtime_attempt(&app, card);
    let handle = fixture_handle(&app, card, entry.session.launch.session_id.as_deref());
    answer_start(&mut app, target, Ok(handle));
    let saved = app.persistent_workspace();
    assert_eq!(saved.chat_drafts[&card].trim(), "independently typed");
    assert_eq!(saved.chat_draft_attachments[&card], [file]);
    assert!(!saved.kept_chat_drafts.contains_key(&entry.card));
}

#[test]
fn a_placeholder_superseded_from_another_channel_closes_with_the_switch() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = retained(directory.path());
    let prepared = successor(&entry.session);
    drop(app.resume_saved_conversation(entry));
    let (card, attempt) = reopening(&app);
    // Another window put the conversation in a channel meanwhile.
    let existing = CardId::new();
    let channel = crate::model::ChannelId::new();
    let project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        directory.path().into(),
        vec![crate::sidebar::SidebarWorktree::from_durable(
            crate::model::WorktreeId::new(),
            directory.path().into(),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(CardState {
        id: existing,
        generation: durable.generation,
        title: "Review peripheral Rust modules".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::Chat(prepared.clone()),
    });
    durable.channels.push(crate::model::ProjectChannel {
        id: channel,
        project_id: project,
        title: "Parser".into(),
        title_source: Default::default(),
        ordinal: 1,
        shared: false,
        cards: vec![existing],
        focused: Some(existing),
        checkout: None,
    });
    app.refresh_sidebar_channels();

    drop(app.update_resume(prepared_answer(card, attempt, Ok(Some(Box::new(prepared))))));
    // The channel holding it is shown, and the placeholder is gone with
    // the strip it was on, rather than left waiting off screen.
    assert_eq!(app.durable.active_channel, Some(channel));
    assert!(app.workspace.order().all(|id| id != card));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert!(!app.reopen_pending(card));
    assert!(!app.chat_start_began(card));
    assert!(
        app.recently_closed
            .iter()
            .all(|(closed, _)| closed.id != card)
    );
}

#[test]
fn a_reopen_answered_after_its_folder_went_away_fails_in_place() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    // An unstarted successor with no saved transcript to show read-only
    // in its place.
    let mut entry = saved(directory.path());
    entry.session.proof = None;
    entry.session.launch.session_id = Some("unsaved-thread".into());
    assert!(chat::is_unstarted_resume_successor(&entry.session));
    assert!(!entry.session.launch.needs_read_only_history());
    drop(app.resume_saved_conversation(entry));
    let (card, attempt) = reopening(&app);
    let path = directory.path().to_path_buf();
    drop(directory);
    // With no daemon to vouch for it, it would resume on its own.
    drop(app.update_resume(prepared_answer(card, attempt, Ok(None))));
    assert!(app.reopen_failed(card));
    assert!(!app.chat_start_began(card));
    assert!(matches!(app.cards.get(&card),
        Some(CardRuntime::Failed(failure))
            if failure.message().contains(&path.display().to_string())));
}

#[test]
fn picker_search_and_stale_results_do_not_change_the_workspace() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    app.resume_ui.generation = 2;
    list(&mut app, 1, vec![saved(directory.path())]);
    assert!(app.resume_ui.rows.is_empty());
    list(&mut app, 2, vec![saved(directory.path())]);
    assert!(app.resume_ui.indexing.is_none());
    let _ = app.update_resume(Action::Query("PERIPHERAL".into()));
    assert_eq!(app.resume_ui.visible.len(), 1);
    let _ = app.update_resume(Action::Query("rust review".into()));
    assert_eq!(app.resume_ui.visible.len(), 1);
    let _ = app.update_resume(Action::Query("not this conversation".into()));
    assert!(app.resume_ui.visible.is_empty());
    let _ = app.update_resume(Action::Submit);
    assert!(app.durable.cards.is_empty());
    let _ = app.update_resume(Action::Close);
    list(&mut app, 2, vec![saved(directory.path())]);
    assert!(!app.resume_ui.open);
    assert!(app.durable.cards.is_empty());
}

/// Newer conversations found while the picker is open land above the
/// selection, which stays on the newest until the reader moves it, and
/// then stays with the row they moved to.
#[test]
fn the_selection_follows_the_reader_not_the_arrivals() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    let generation = app.resume_ui.generation;
    let older = saved(directory.path());
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![older.clone()], vec![older.session.clone()]),
    ));
    let found = |updated_at_unix_ms| found(directory.path(), "Newer", updated_at_unix_ms);
    let arrive = |app: &mut Cagents, updated_at_unix_ms| {
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::Found {
                conversations: vec![found(updated_at_unix_ms)],
                keys: Vec::new(),
                titles: Vec::new(),
                matched: Vec::new(),
                read: 1,
            },
        ));
    };
    let selected = |app: &Cagents| app.resume_ui.selected_row().unwrap().card;
    arrive(&mut app, 2);
    assert_ne!(selected(&app), older.card, "the newest is first");
    let _ = app.resume_key_event(&keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::ArrowDown),
        modified_key: keyboard::Key::Named(keyboard::key::Named::ArrowDown),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    });
    assert_eq!(selected(&app), older.card);
    arrive(&mut app, 3);
    assert_eq!(selected(&app), older.card, "the reader's choice holds");
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::Found {
            conversations: (4..104).map(found).collect(),
            keys: Vec::new(),
            titles: Vec::new(),
            matched: Vec::new(),
            read: 1,
        },
    ));
    assert_eq!(selected(&app), older.card);
    assert_eq!(
        app.resume_ui.selected_index(),
        Some(102),
        "it moves down past the hundred newer rows"
    );
}

fn press(app: &mut Cagents, key: keyboard::key::Named) {
    let _ = app.resume_key_event(&keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(key),
        modified_key: keyboard::Key::Named(key),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    });
}

/// Every match is in the one list: the keyboard walks past what a
/// screen holds without asking for more, and stops at the last.
#[test]
fn the_keyboard_reaches_every_row() {
    use keyboard::key::Named;
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    let generation = app.resume_ui.generation;
    list(
        &mut app,
        generation,
        (0..120).map(|_| saved(directory.path())).collect(),
    );
    assert_eq!(app.resume_ui.visible.len(), 120);
    let page = view::ROWS.page(view::FIRST_VIEW);
    for _ in 0..10 {
        press(&mut app, Named::PageDown);
    }
    assert_eq!(app.resume_ui.selected_index(), Some(10 * page));
    while app.resume_ui.selected_index().is_some_and(|at| at < 110) {
        press(&mut app, Named::ArrowDown);
    }
    for _ in 0..10 {
        press(&mut app, Named::PageDown);
    }
    assert_eq!(
        app.resume_ui.selected_index(),
        Some(119),
        "and stops at the last"
    );
    press(&mut app, Named::PageUp);
    assert_eq!(app.resume_ui.selected_index(), Some(119 - page));
    press(&mut app, Named::ArrowDown);
    press(&mut app, Named::ArrowUp);
    assert_eq!(app.resume_ui.selected_index(), Some(119 - page));
    // With nothing typed, Home and End are the list's; with text, the field's.
    press(&mut app, Named::Home);
    assert_eq!(app.resume_ui.selected_index(), Some(0));
    press(&mut app, Named::End);
    assert_eq!(app.resume_ui.selected_index(), Some(119));
    app.resume_ui.query = "typed".into();
    press(&mut app, Named::Home);
    assert_eq!(app.resume_ui.selected_index(), Some(119));
}

/// Focus stays in the search while the keys move the selection, so the
/// search names the chosen conversation to a screen reader: an editable
/// combo box over the matches' list box, whose active descendant is the
/// chosen row, the one option marked selected. Only the rows in and near
/// view are built, so each says where it is among all the matches.
#[test]
fn the_search_names_the_chosen_conversation_to_assistive_technologies() {
    use iced::advanced::{Layout, layout, widget::Tree};
    use iced_accessibility::{
        A11yId, IdEq,
        accesskit::{NodeId, Role},
    };
    use keyboard::key::Named;
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    let generation = app.resume_ui.generation;
    list(
        &mut app,
        generation,
        (0..120).map(|_| saved(directory.path())).collect(),
    );
    // The list's view, as it reports it once drawn.
    let offset = app.resume_ui.results.offset();
    app.resume_ui.results.reported(offset, 400.0);
    let check = |app: &Cagents| {
        let renderer = crate::app::tests::headless_renderer();
        let mut element = app.resume_dialog().expect("the picker is open");
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1200.0, 900.0)),
        );
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        let nodes: Vec<_> = accessible
            .root()
            .iter()
            .chain(accessible.children())
            .collect();
        let by_id = |id: NodeId| {
            let id = A11yId::from(id);
            nodes
                .iter()
                .find(|node| IdEq::eq(node.id(), &id))
                .map(|node| node.node())
                .expect("the node is in the tree")
        };
        let row = |card| NodeId::from(A11yId::from(view::row_id(card)));
        let index = app.resume_ui.selected_index().unwrap();
        let chosen = app.resume_ui.selected_row().unwrap().card;
        let field = nodes
            .iter()
            .map(|node| node.node())
            .find(|node| node.role() == Role::EditableComboBox)
            .expect("the search reads as a combo box");
        assert_eq!(field.active_descendant(), Some(row(chosen)));
        let [list] = field.controls() else {
            panic!("the search controls one list: {:?}", field.controls());
        };
        let list = by_id(*list);
        assert_eq!(list.role(), Role::ListBox);
        assert!(list.children().contains(&row(chosen)));
        let option = by_id(row(chosen));
        assert_eq!(option.role(), Role::ListBoxOption);
        assert_eq!(option.is_selected(), Some(true));
        assert_eq!(option.position_in_set(), Some(index));
        assert_eq!(option.size_of_set(), Some(120));
        let others: Vec<_> = list
            .children()
            .iter()
            .filter(|id| **id != row(chosen))
            .map(|id| by_id(*id))
            .collect();
        assert!(!others.is_empty(), "the rows near it are built too");
        for other in others {
            assert_eq!(other.role(), Role::ListBoxOption);
            assert_eq!(other.is_selected(), Some(false));
        }
    };
    check(&app);
    press(&mut app, Named::PageDown);
    press(&mut app, Named::PageDown);
    press(&mut app, Named::ArrowDown);
    assert_eq!(
        app.resume_ui.selected_index(),
        Some(2 * view::ROWS.page(400.0) + 1)
    );
    check(&app);
}

/// `/resume` lists conversations to go to, so the one it was typed in,
/// where the reader already is, is not among them.
#[test]
fn resume_does_not_offer_the_conversation_it_was_typed_in() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    let generation = app.resume_ui.generation;
    let here = SavedConversation {
        open: true,
        updated_at_unix_ms: 2,
        ..saved(directory.path())
    };
    let earlier = saved(directory.path());
    app.resume_ui.asked_from = Some(here.card);
    list(&mut app, generation, vec![here, earlier.clone()]);
    let listed = app
        .resume_ui
        .visible
        .iter()
        .map(|&index| app.resume_ui.rows[index].card)
        .collect::<Vec<_>>();
    assert_eq!(listed, [earlier.card]);
}

/// The picker opens on its project, with its worktree and every
/// project a keystroke away, each counted.
/// Tab chooses where to look, so COSMIC's traversal is off while the
/// picker is open: otherwise the keyboard leaves the search for a scope
/// button, and Enter presses it instead of resuming.
#[test]
fn the_picker_owns_tab_while_open() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.core.set_keyboard_nav(true);
    drop(app.update_resume(Action::Open));
    assert!(app.resume_ui.open);
    assert!(!app.core.keyboard_nav());
    drop(app.update_resume(Action::Close));
    assert!(app.core.keyboard_nav(), "the reader's setting comes back");

    app.core.set_keyboard_nav(false);
    drop(app.update_resume(Action::Open));
    drop(app.update_resume(Action::Close));
    assert!(!app.core.keyboard_nav(), "an existing choice is kept");
}

#[test]
fn the_picker_looks_in_its_project_until_told_to_look_wider() {
    let project = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let worktree = project.path().join(".worktrees/fix-auth");
    std::fs::create_dir_all(&worktree).unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    app.resume_ui.scope = Some(Scope {
        reach: Reach::Project,
        project: "project".into(),
        roots: vec![project.path().into()],
        worktree: Some(WorktreeScope {
            label: "fix-auth".into(),
            roots: vec![worktree.clone()],
            nested: Vec::new(),
        }),
        ..Scope::default()
    });
    let entry = |directory: &Path| {
        let mut entry = saved(directory);
        entry.card = CardId::new();
        entry.session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        entry
    };
    let inside = entry(&project.path().join("src"));
    let branch = entry(&worktree);
    let outside = entry(elsewhere.path());
    let generation = app.resume_ui.generation;
    list(
        &mut app,
        generation,
        vec![inside.clone(), branch.clone(), outside.clone()],
    );
    let listed = |app: &Cagents| {
        let mut cards = app
            .resume_ui
            .visible
            .iter()
            .map(|&index| app.resume_ui.rows[index].card)
            .collect::<Vec<_>>();
        cards.sort();
        cards
    };
    let sorted = |mut cards: Vec<CardId>| {
        cards.sort();
        cards
    };
    assert_eq!(listed(&app), sorted(vec![inside.card, branch.card]));
    assert_eq!(app.resume_ui.counts, [1, 2, 3, 0]);
    let tab = |app: &mut Cagents, shift: bool| {
        let mut event = crate::app::dialog_ui::tests::key_press(keyboard::key::Named::Tab);
        if let keyboard::Event::KeyPressed { modifiers, .. } = &mut event {
            *modifiers = if shift {
                keyboard::Modifiers::SHIFT
            } else {
                keyboard::Modifiers::empty()
            };
        }
        assert!(
            app.resume_key_event(&event).is_some(),
            "Tab chooses where to look"
        );
    };
    tab(&mut app, false);
    assert_eq!(listed(&app).len(), 3, "everywhere");
    tab(&mut app, false);
    assert_eq!(listed(&app), [branch.card], "wraps around to the worktree");
    tab(&mut app, true);
    assert_eq!(listed(&app).len(), 3, "Shift+Tab goes back");
    let _ = app.update_resume(Action::Reach(Reach::Project));
    let _ = app.update_resume(Action::Query("zzzz".into()));
    assert!(listed(&app).is_empty());
    assert_eq!(app.resume_ui.counts, [0, 0, 0, 0]);
}

/// Chats of other projects can be read before this one's, so an empty list says
/// that none are here, or match, only once all were read.
#[test]
fn an_empty_list_denies_no_chat_while_chats_are_still_being_read() {
    let here = tempfile::tempdir().unwrap();
    let there = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    app.resume_ui.scope = Some(Scope {
        reach: Reach::Project,
        project: "shop".into(),
        roots: vec![here.path().into()],
        worktree: None,
        ..Scope::default()
    });
    let generation = app.resume_ui.generation;
    list(&mut app, generation, vec![saved(there.path())]);
    assert!(app.resume_ui.visible.is_empty());

    app.resume_ui.indexing = Some((1, 4));
    assert_eq!(app.resume_empty_reason(), "Looking for chats in shop…");
    let _ = app.update_resume(Action::Query("zzzz".into()));
    assert_eq!(
        app.resume_empty_reason(),
        "No chats match “zzzz” yet. Still looking…"
    );

    app.resume_ui.indexing = None;
    assert_eq!(
        app.resume_empty_reason(),
        "No chats match “zzzz” yet. Still looking…"
    );
    hears(&mut app, Vec::new(), false);
    assert_eq!(app.resume_empty_reason(), "No chats match “zzzz”.");
    let _ = app.update_resume(Action::Query(String::new()));
    assert_eq!(app.resume_empty_reason(), "No chats in shop yet.");
}

/// The widest reach is one computer's chats, so it goes by that computer and
/// promises none of a linked one's.
#[test]
fn the_widest_reach_is_named_after_its_computer() {
    let scope = Scope {
        project: "shop".into(),
        ..Scope::default()
    };
    assert_eq!(scope.label(Reach::Everywhere), "This computer");
    assert_eq!(Reach::Everywhere.icon(), Some(Icon::Display));
    assert_eq!(scope.place(Reach::Everywhere), "on this computer");
    assert_eq!(scope.place(Reach::Project), "in shop");
}

/// In a window on another computer the widest reach is that computer's, with
/// the name and icon the device menu gives it.
#[test]
fn the_widest_reach_of_a_device_window_is_that_device() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_REACH";
    const TEST: &str = "app::resume_ui::tests::the_widest_reach_of_a_device_window_is_that_device";
    if !in_own_process(CHILD, TEST) {
        return;
    }
    crate::device::save(crate::device::Device {
        name: "studio".into(),
        host: "fixture-device".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("studio")).unwrap();

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let scope = Scope {
        reach: Reach::Everywhere,
        project: "shop".into(),
        ..Scope::default()
    };
    assert_eq!(Reach::Everywhere.icon(), Some(Icon::Server));
    assert_eq!(scope.label(Reach::Everywhere), "studio");
    assert_eq!(scope.place(Reach::Everywhere), "on studio");
    assert_eq!(Reach::Project.icon(), Some(Icon::Folder));
    assert_eq!(scope.place(Reach::Project), "in shop");

    let directory = tempfile::tempdir().unwrap();
    app.resume_ui.open = true;
    let generation = app.resume_ui.generation;
    list(&mut app, generation, vec![saved(directory.path())]);
    app.resume_ui.scope = Some(scope);
    app.resume_ui.indexing = Some((1, 4));
    assert_eq!(app.resume_empty_reason(), "Looking for chats on studio…");
    app.resume_ui.indexing = None;
    assert_eq!(app.resume_empty_reason(), "No chats on studio yet.");
}

/// Choosing a chat that runs in a terminal of this window goes to that
/// terminal, so its row says it is open, however the row was found. One whose
/// agent ended there is not.
#[test]
fn a_chat_running_in_a_terminal_here_is_listed_as_open() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = saved(directory.path());
    let mut seed = entry.session.clone();
    seed.launch.session_id = None;
    let mut transcript = found(directory.path(), "Found", 5);
    let mut summary = (*transcript.summary).clone();
    summary.id = entry.session.launch.session_id.clone().unwrap();
    transcript.summary = Arc::new(summary);
    let recipe = entry.session.launch.terminal_recipe().unwrap();
    let source = crate::app::terminal_session_with_id(recipe, TerminalId::new());
    drop(app.insert_terminal_card(source, None));
    let terminal = app.workspace.focused().unwrap();
    app.cards.insert(terminal, CardRuntime::Completed);
    app.set_presence(terminal, Exposure::Visible, Residency::Hibernated);

    for ended in [false, true] {
        if ended {
            let CardKind::Terminal(session) = &mut app.card_state_mut(terminal).unwrap().kind
            else {
                unreachable!();
            };
            session.continuity = TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            };
        }
        assert_eq!(
            app.existing_conversation_card(&entry.session, None),
            (!ended).then_some(terminal)
        );
        for from_history in [false, true] {
            let generation = reopen(&mut app);
            let entries = if from_history {
                Vec::new()
            } else {
                vec![entry.clone()]
            };
            let _ = app.update_resume(Action::Indexed(
                generation,
                Progress::saved(entries, vec![seed.clone()]),
            ));
            if from_history {
                let _ = app.update_resume(Action::Indexed(
                    generation,
                    Progress::Found {
                        conversations: vec![transcript.clone()],
                        keys: Vec::new(),
                        titles: Vec::new(),
                        matched: Vec::new(),
                        read: 1,
                    },
                ));
            }
            let [row] = &app.resume_ui.rows[..] else {
                panic!("one row lists the chat")
            };
            assert_eq!(row.open, !ended, "from history: {from_history}");
            assert!(!row.elsewhere);
        }
    }
}

/// Choosing a chat whose waiting messages were kept opens them as a new draft,
/// so its row doesn't say open while a terminal runs the conversation itself.
#[test]
fn a_kept_queue_is_not_listed_as_open_beside_its_running_terminal() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let kept = retained(directory.path());
    let queued = chat::QueuedMessage::new("archived".into(), "Review the saved change".into());
    assert!(app.keep_reopened_queue(
        kept.card,
        &kept.session,
        &chat::ExitedQueue {
            messages: vec![queued],
            account_scope: None,
            confirmed_session: kept.session.launch.session_id.clone(),
        },
    ));
    let ordinary = saved(directory.path());
    let recipe = ordinary.session.launch.terminal_recipe().unwrap();
    let source = crate::app::terminal_session_with_id(recipe, TerminalId::new());
    drop(app.insert_terminal_card(source, None));
    let terminal = app.workspace.focused().unwrap();
    app.cards.insert(terminal, CardRuntime::Completed);
    app.set_presence(terminal, Exposure::Visible, Residency::Hibernated);

    let mut seed = ordinary.session.clone();
    seed.launch.session_id = None;
    let generation = reopen(&mut app);
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![kept.clone(), ordinary.clone()], vec![seed]),
    ));
    let open = |card| {
        app.resume_ui
            .rows
            .iter()
            .find(|row| row.card == card)
            .expect("both are listed")
            .open
    };
    assert!(!open(kept.card));
    assert!(open(ordinary.card));
}

/// Two chats in one folder that their agent hasn't named are two chats:
/// reopening one never goes to the other.
#[test]
fn an_unnamed_chat_is_open_only_in_its_own_pane() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let open = super::super::chat_ui::tests::live_chat_in(
        &mut app,
        Provider::Claude,
        directory.path(),
        None,
    );
    let CardKind::Chat(unnamed) = app.card_state(open).unwrap().kind.clone() else {
        unreachable!()
    };
    assert_eq!(app.existing_conversation_card(&unnamed, None), Some(open));
    let mut other = unnamed;
    other.id = TerminalId::new();
    assert_eq!(app.existing_conversation_card(&other, None), None);
}

/// Resuming a chat another window has open is refused, so its row says where
/// it is rather than that resuming switches to it.
#[test]
fn a_chat_open_in_another_window_is_not_offered_as_open_here() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    let generation = app.resume_ui.generation;
    let mut entry = saved(directory.path());
    entry.open = true;
    let card = entry.card;
    list(&mut app, generation, vec![entry]);
    let row = app.resume_ui.selected_row().unwrap();
    assert!(row.open && row.elsewhere);

    let _ = app.update_resume(Action::Resume(card));
    assert!(app.durable.cards.is_empty());
    assert!(
        app.resume_ui
            .error
            .as_deref()
            .is_some_and(|error| error.contains("open outside this window"))
    );
}

/// A word in the title ranks above the same word elsewhere in the
/// conversation, which ranks above a loose match of the title. Chats that
/// match alike are listed newest first, wherever in the title the word is.
#[test]
fn search_ranks_the_title_over_what_was_said_over_a_loose_match() {
    let directory = tempfile::tempdir().unwrap();
    let row = |title: &str, asked: &str, updated_at_unix_ms| {
        let mut found = found(directory.path(), title, updated_at_unix_ms);
        found.summary = Arc::new(scan::Summary {
            asked: asked.into(),
            ..scan::Summary::clone(&found.summary)
        });
        Row::found(found, Provider::Claude, String::new(), "project".into())
    };
    let rows = vec![
        row("Rename the parser", "", 4),
        row("Sweep warnings", "the parser panics on empty input", 3),
        row("Port a rewrite", "", 2),
        row("Parser recovery", "", 1),
        row("Unrelated", "", 0),
    ];
    let titles = |rows: &[Row], query: &str| {
        let (visible, _) = resume_matches(rows, query, &heard::Listening::default(), None, None);
        visible
            .into_iter()
            .map(|index| rows[index].title.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        titles(&rows, "parser"),
        ["Rename the parser", "Parser recovery", "Sweep warnings"]
    );
    assert_eq!(titles(&rows, "rwrt"), ["Port a rewrite"]);
    assert!(
        titles(&rows, "prt rwrt").is_empty(),
        "the letters of several words are in most long titles"
    );
    assert_eq!(titles(&rows, "empty parser"), ["Sweep warnings"]);
    assert_eq!(
        titles(&rows, "").len(),
        5,
        "an empty search lists everything, newest first"
    );

    // A word that names only where conversations ran matches them all
    // alike, so they stay newest first rather than shortest title first.
    let place = |title: &str, place: &str, updated_at_unix_ms| {
        let found = found(directory.path(), title, updated_at_unix_ms);
        Row::found(found, Provider::Claude, String::new(), place.into())
    };
    let rows = vec![
        place(
            "Move the billing exports to the new queue",
            "old-migration",
            3,
        ),
        place("Profile", "old-migration", 2),
        place("Draft the release notes", "main", 1),
    ];
    assert_eq!(
        titles(&rows, "old-migration"),
        ["Move the billing exports to the new queue", "Profile"]
    );
}

/// Each reach lists what comparing a folder with every one of its directories
/// would, however deep the folder is inside one or like one it is named.
#[test]
fn a_conversation_is_placed_as_comparing_every_directory_places_it() {
    let paths = |paths: &[&str]| paths.iter().map(PathBuf::from).collect::<Vec<_>>();
    let scope = Scope {
        reach: Reach::Project,
        project: "shop".into(),
        roots: paths(&[
            "/w/shop",
            "/w/shop/.worktrees/fix",
            "/w/shop/.worktrees/fix/apart",
            "/elsewhere/port",
        ]),
        worktree: Some(WorktreeScope {
            label: "fix".into(),
            roots: paths(&["/w/shop/.worktrees/fix", "/real/fix"]),
            nested: paths(&[
                "/w/shop/.worktrees/fix/apart",
                "/w/shop/.worktrees/fix/.worktrees",
            ]),
        }),
        ..Scope::default()
    };
    let rows = [
        "/",
        "/w",
        "/w/shop",
        "/w/shop/",
        "/w/shop/./src",
        "/w/shopping",
        "/w/shop/.worktrees",
        "/w/shop/.worktrees/fix",
        "/w/shop/.worktrees/fix/src/deep",
        "/w/shop/.worktrees/fix-2",
        "/w/shop/.worktrees/fix/apart",
        "/w/shop/.worktrees/fix/apart/src",
        "/w/shop/.worktrees/fix/.worktrees/gone",
        "/real/fix/src",
        "/elsewhere",
        "/elsewhere/port/src",
    ]
    .map(|directory| {
        let found = found(Path::new(directory), "Port", 1);
        Row::found(found, Provider::Claude, String::new(), String::new())
    });
    let worktree = scope.worktree.as_ref().unwrap();
    let mut places = Places::new(&scope);
    let mut listed = [0; Reach::ALL.len()];
    // Once more, as a folder looked up before is not looked up again.
    for row in rows.iter().chain(&rows) {
        let inside = |directories: &[PathBuf]| {
            let mut directories = directories.iter();
            directories.any(|directory| row.directory.starts_with(directory))
        };
        let expected = [
            inside(&worktree.roots) && !inside(&worktree.nested),
            inside(&scope.roots),
            true,
            false,
        ];
        assert_eq!(places.reaches(row), expected, "{}", row.directory.display());
        for (listed, expected) in listed.iter_mut().zip(expected) {
            *listed += usize::from(expected);
        }
    }
    assert_eq!(listed, [3, 11, 16, 0].map(|rows| rows * 2));
}

/// Providers record the folder a link leads to, so what ran in a project
/// opened by its link is listed by either path.
#[test]
fn a_project_opened_by_a_link_lists_what_ran_where_it_leads() {
    let directory = tempfile::tempdir().unwrap();
    let real = directory.path().canonicalize().unwrap().join("real");
    let link = real.with_file_name("link");
    std::fs::create_dir_all(real.join("apart")).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let scope = Scope {
        reach: Reach::Worktree,
        project: "shop".into(),
        roots: vec![link.clone()],
        worktree: Some(WorktreeScope {
            label: "main".into(),
            roots: vec![link.clone()],
            nested: vec![link.join("apart")],
        }),
        ..Scope::default()
    };
    let mut app = crate::app::tests::context_inspector_test_app(false);
    for directory in [real.join("src"), link.join("src"), real.join("apart")] {
        let mut entry = saved(&directory);
        entry.session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        closed_with(&mut app, &entry, "Ask about the invoice");
    }
    list_kept_within(&mut app, Some(scope));
    assert_eq!(app.resume_ui.counts, [2, 3, 3, 3]);
    let scope = app.resume_ui.scope.as_ref().unwrap();
    assert_eq!(scope.roots, [link, real]);
}

/// A title that only has the letters of the word is listed and counted when no
/// chat has the word, not beside one that does, wherever that one is.
#[test]
fn a_loose_match_is_listed_only_when_no_chat_has_the_word() {
    let (here, there) = (Path::new("/here"), Path::new("/there"));
    let row = |directory: &Path, title: &str| {
        let found = found(directory, title, 1);
        Row::found(found, Provider::Claude, String::new(), String::new())
    };
    let scope = Scope {
        reach: Reach::Project,
        project: "project".into(),
        roots: vec![here.into()],
        worktree: None,
        ..Scope::default()
    };
    let matches = |rows: &[Row], query: &str, scope: Option<&Scope>| {
        resume_matches(rows, query, &heard::Listening::default(), scope, None)
    };
    let mut rows = vec![row(here, "Port a rewrite")];
    assert_eq!(
        matches(&rows, "port", Some(&scope)),
        (vec![0], [0, 1, 1, 0])
    );
    assert_eq!(matches(&rows, "prt", Some(&scope)), (vec![0], [0, 1, 1, 0]));
    rows.push(row(there, "Read the prt file"));
    assert_eq!(matches(&rows, "prt", Some(&scope)), (vec![], [0, 0, 1, 0]));
    assert_eq!(matches(&rows, "prt", None), (vec![1], [0, 0, 1, 0]));
}

/// The row the reader chose stays the one Enter resumes when a chat that has
/// the word is read after it, until the reader looks elsewhere.
#[test]
fn a_chosen_loose_match_stays_chosen_when_a_chat_with_the_word_arrives() {
    let (here, there) = (Path::new("/here"), Path::new("/there"));
    let row = |directory: &Path, title: &str, updated_at_unix_ms| {
        let found = found(directory, title, updated_at_unix_ms);
        Row::found(found, Provider::Claude, String::new(), String::new())
    };
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    app.resume_ui.scope = Some(Scope {
        reach: Reach::Project,
        project: "project".into(),
        roots: vec![here.into()],
        worktree: None,
        ..Scope::default()
    });
    app.resume_ui.rows = vec![
        row(here, "Port a rewrite", 3),
        row(here, "Part of the plan", 2),
    ];
    let _ = app.update_resume(Action::Query("prt".into()));
    press(&mut app, keyboard::key::Named::ArrowDown);
    let arrives = |app: &mut Cagents, row: Row| {
        let selected = app.resume_ui.selection_to_keep();
        app.resume_ui.rows.push(row);
        app.resume_rows_changed(selected);
    };
    let listed = |app: &Cagents| {
        let state = &app.resume_ui;
        state
            .visible
            .iter()
            .map(|&index| state.rows[index].title.clone())
            .collect::<Vec<_>>()
    };
    let chosen = |app: &Cagents| app.resume_ui.selected_row().unwrap().title.clone();
    assert_eq!(chosen(&app), "Part of the plan");

    arrives(&mut app, row(there, "Read the prt file", 1));
    assert_eq!(listed(&app), ["Part of the plan"]);
    assert_eq!(chosen(&app), "Part of the plan");
    // Each reach counts what it lists: elsewhere, only the chat with the word.
    assert_eq!(app.resume_ui.counts, [0, 1, 1, 0]);

    arrives(&mut app, row(here, "Open a prt file", 4));
    assert_eq!(listed(&app), ["Part of the plan", "Open a prt file"]);
    assert_eq!(chosen(&app), "Part of the plan");
    assert_eq!(app.resume_ui.counts, [0, 2, 2, 0]);

    let _ = app.update_resume(Action::Reach(Reach::Everywhere));
    assert_eq!(listed(&app), ["Open a prt file", "Read the prt file"]);
    assert_eq!(app.resume_ui.counts, [0, 1, 2, 0]);
}

/// An open picker listing a chat for each of `titles`, the newest first.
fn searching(directory: &Path, titles: &[&str]) -> Cagents {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    app.resume_ui.rows = titles
        .iter()
        .zip((1..=100).rev())
        .map(|(title, at)| {
            let found = found(directory, title, at);
            Row::found(found, Provider::Claude, String::new(), "project".into())
        })
        .collect();
    app.refilter_resume();
    app
}

/// `line` as said by the agent in the chat titled `title`, which has all of a
/// query of `words` words.
fn said_in(app: &Cagents, title: &str, words: u32, line: &str) -> Heard {
    let mut rows = app.resume_ui.rows.iter();
    let row = rows.find(|row| row.title == title).unwrap();
    Heard {
        provider: row.provider,
        conversation: row.conversation().unwrap().into(),
        words: (1 << words) - 1,
        whole: true,
        together: true,
        passages: vec![Passage {
            by_reader: false,
            text: line.into(),
        }],
    }
}

fn hears(app: &mut Cagents, heard: Vec<Heard>, reading: bool) {
    let messages = Messages {
        heard,
        read: 50,
        total: 100,
        reading,
        failed: false,
    };
    let question = app.resume_ui.listening.question();
    // As if the list had been looked at since the last answer.
    app.resume_ui.top = None;
    let _ = app.update_resume(Action::Heard(question, Ok(messages)));
}

fn listed(app: &Cagents) -> Vec<&str> {
    let state = &app.resume_ui;
    let rows = state.visible.iter().map(|&index| &state.rows[index]);
    rows.map(|row| row.title.as_str()).collect()
}

/// The rows keep the start of what was asked and the last reply. The daemon
/// tells of the rest a moment after the reader stops typing.
#[test]
fn a_chat_is_found_by_what_was_said_in_the_middle_of_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = searching(directory.path(), &["Sweep warnings", "Port a rewrite"]);
    let _ = app.update_resume(Action::Query("Marmalade".into()));
    let earlier = app.resume_ui.listening.question();
    let _ = app.update_resume(Action::Query("Marmalade  clause".into()));
    assert!(listed(&app).is_empty());
    assert!(app.resume_ui.listening.pending());

    let line = "It is the marmalade clause that fails";
    let told = said_in(&app, "Port a rewrite", 2, line);
    let late = Messages {
        heard: vec![said_in(&app, "Sweep warnings", 2, "marmalade")],
        ..Messages::default()
    };
    let _ = app.update_resume(Action::Heard(earlier, Ok(late)));
    assert!(listed(&app).is_empty(), "the reader has typed past it");

    hears(&mut app, vec![told], false);
    assert_eq!(listed(&app), ["Port a rewrite"]);
    assert!(!app.resume_ui.listening.pending());
    let state = &app.resume_ui;
    let row = state.selected_row().unwrap();
    let search = Search::of(state).unwrap();
    assert_eq!(search.passage(row).as_deref(), Some(line));
    let summary = row.summary.as_deref().unwrap();
    assert_eq!(
        search.said_beside(row, summary, &[]),
        Some((false, line.to_owned()))
    );
    assert_eq!(search.said_beside(row, summary, &[line]), None);

    // Until the next answer, what was told answers for itself.
    let _ = app.update_resume(Action::Query("clause that".into()));
    assert_eq!(listed(&app), ["Port a rewrite"]);
    let _ = app.update_resume(Action::Query("clause that passes".into()));
    assert!(listed(&app).is_empty());
    let _ = app.update_resume(Action::Query(String::new()));
    assert_eq!(listed(&app), ["Sweep warnings", "Port a rewrite"]);
}

/// The message a chat was found by is from somewhere in the middle, so the
/// preview doesn't set it as the answer to the first one.
#[test]
fn what_a_chat_was_found_by_does_not_read_as_an_answer_to_its_first_message() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = searching(directory.path(), &["Port a rewrite"]);
    let summary = Arc::make_mut(app.resume_ui.rows[0].summary.as_mut().unwrap());
    summary.first_prompt = Some("Port the rewrite".into());
    summary.last_prompt = Some("Commit it".into());
    summary.last_reply = Some("All of it is committed".into());
    (summary.prompts, summary.replies) = (12, 12);
    let asides = |app: &Cagents| {
        let row = app.resume_ui.selected_row().unwrap();
        let drawn = crate::app::chat_ui::tests::texts(
            app.resume_conversation(row),
            iced::Size::new(500.0, 800.0),
        );
        drawn
            .into_iter()
            .filter(|text| text == "Further on" || text.contains("more message"))
            .collect::<Vec<_>>()
    };
    assert_eq!(asides(&app), ["21 more messages"]);

    let _ = app.update_resume(Action::Query("marmalade clause".into()));
    let line = "It is the marmalade clause that fails";
    let told = said_in(&app, "Port a rewrite", 2, line);
    hears(&mut app, vec![told], false);
    assert_eq!(asides(&app), ["Further on", "20 more messages"]);

    // Alone at the top it answers nothing.
    let summary = Arc::make_mut(app.resume_ui.rows[0].summary.as_mut().unwrap());
    summary.first_prompt = summary.last_prompt.clone();
    assert_eq!(asides(&app), ["21 more messages"]);
}

/// The task a session starts an agent with is that session's, so the preview
/// says who sent it, above whatever the person wrote later.
#[test]
fn an_agents_task_is_shown_as_the_message_of_the_session_that_sent_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = searching(directory.path(), &["Port the config parser"]);
    let summary = Arc::make_mut(app.resume_ui.rows[0].summary.as_mut().unwrap());
    summary.task = Some(scan::Task {
        from: "coordinator".into(),
        text: "Port the config parser".into(),
    });
    summary.last_reply = Some("All of it is ported".into());
    summary.replies = 3;
    let shown = |app: &Cagents| {
        let row = app.resume_ui.selected_row().unwrap();
        crate::app::chat_ui::tests::texts(
            app.resume_conversation(row),
            iced::Size::new(500.0, 800.0),
        )
    };
    let task = "Message from coordinator · Port the config parser";
    let drawn = shown(&app);
    assert_eq!(drawn[..2], [task, "2 more messages"], "{drawn:?}");
    assert!(!drawn.iter().any(|text| text == "Port the config parser"));

    let summary = Arc::make_mut(app.resume_ui.rows[0].summary.as_mut().unwrap());
    summary.first_prompt = Some("Rename the login fields too".into());
    summary.last_prompt = summary.first_prompt.clone();
    summary.prompts = 1;
    let drawn = shown(&app);
    assert_eq!(
        drawn[..3],
        [task, "2 more messages", "Rename the login fields too"],
        "{drawn:?}"
    );
}

/// A chat opens at the words that were said in it. Its title and place are
/// not in its messages, so their words would find nothing there.
#[test]
fn a_chat_is_opened_at_the_words_said_in_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = searching(directory.path(), &["Port a rewrite"]);
    let words = |app: &Cagents| {
        let search = Search::of(&app.resume_ui)?;
        search.words_said(&app.resume_ui.rows[0])
    };
    assert_eq!(words(&app), None);
    let line = "The marmalade clause fails";
    let (first, last) = ("Here the marmalade is missing", "and a clause is left over");
    for (query, lines, together, opens_at) in [
        (
            "Marmalade  clause",
            vec![line],
            true,
            Some("Marmalade clause"),
        ),
        (
            "clause marmalade",
            vec![line],
            true,
            Some("clause marmalade"),
        ),
        // Lines of one long message, then of two messages.
        (
            "marmalade clause",
            vec![first, last],
            true,
            Some("marmalade clause"),
        ),
        (
            "marmalade left",
            vec![first, last],
            false,
            Some("marmalade"),
        ),
        ("port marmalade", vec![line], false, Some("marmalade")),
        ("port rewrite", vec![line], false, None),
        ("claude", vec![line], false, None),
    ] {
        let _ = app.update_resume(Action::Query(query.into()));
        let mut told = said_in(&app, "Port a rewrite", 0, "");
        told.whole = false;
        told.together = together;
        told.passages = lines
            .iter()
            .map(|&text| Passage {
                by_reader: false,
                text: text.into(),
            })
            .collect();
        hears(&mut app, vec![told], false);
        assert_eq!(words(&app).as_deref(), opens_at, "{query} in {lines:?}");
    }
}

/// The picked chat goes to those words once it shows its messages, and only
/// the once. Opening the picker again gives that up.
#[test]
fn a_picked_chat_goes_to_what_it_was_found_by_once_it_shows() {
    use super::super::chat_ui::tests::live_chat_in;
    use super::super::chat_ui::{found_for_test, show_chat_snapshot_for_test};

    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let mut entry = saved(directory.path());
    let conversation = entry.session.launch.session_id.clone().unwrap();
    let card = live_chat_in(
        &mut app,
        Provider::Claude,
        directory.path(),
        Some(&conversation),
    );
    let CardKind::Chat(session) = &app.card_state(card).unwrap().kind else {
        panic!("the chat is open");
    };
    entry.session = session.clone();
    let title = entry.title.clone();
    app.resume_ui.open = true;
    list(&mut app, 0, vec![entry]);
    let _ = app.update_resume(Action::Query("marmalade".into()));
    let told = said_in(&app, &title, 1, "The marmalade clause fails");
    hears(&mut app, vec![told], false);
    drop(app.update_resume(Action::Submit));
    assert!(!app.resume_ui.open);

    // It has nothing to look through yet.
    drop(app.arrive_from_resume());
    assert_eq!(found_for_test(&app, card), None);
    assert!(app.resume_ui.destination.is_some());

    let shown = |text: &str| chat::Snapshot {
        ready: true,
        session_id: Some(conversation.clone()),
        items: vec![Arc::new(chat::Item {
            id: "said".into(),
            role: chat::Role::Assistant,
            content: chat::ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            at: None,
            started_at: None,
        })],
        ..chat::Snapshot::default()
    };
    show_chat_snapshot_for_test(&mut app, card, shown("The marmalade clause fails"));
    drop(app.arrive_from_resume());
    assert_eq!(found_for_test(&app, card), Some("marmalade"));
    assert!(app.resume_ui.destination.is_none());
}

/// More is found while the daemon still reads, but the chat the reader has
/// highlighted stays the one Enter opens.
#[test]
fn what_is_heard_later_does_not_move_the_choice() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = searching(directory.path(), &["Sweep warnings", "Port a rewrite"]);
    let _ = app.update_resume(Action::Query("clause".into()));
    let first = said_in(&app, "Port a rewrite", 1, "a clause");
    let second = said_in(&app, "Sweep warnings", 1, "another clause");
    hears(&mut app, vec![first.clone()], true);
    assert_eq!(listed(&app), ["Port a rewrite"]);
    let listening = &app.resume_ui.listening;
    assert!(listening.pending());
    assert_eq!(
        listening.progress().as_deref(),
        Some("still reading chats, 50%")
    );

    hears(&mut app, vec![first, second.clone()], false);
    assert_eq!(listed(&app), ["Port a rewrite", "Sweep warnings"]);
    let chosen = app.resume_ui.selected_row().unwrap();
    assert_eq!(chosen.title, "Port a rewrite");
    assert_eq!(app.resume_ui.listening.progress(), None);

    let asked = app.resume_ui.listening.question();
    let _ = app.update_resume(Action::Close);
    let late = Messages {
        heard: vec![second],
        ..Messages::default()
    };
    let _ = app.update_resume(Action::Heard(asked, Ok(late)));
    assert!(!app.resume_ui.open);
    assert!(!app.resume_ui.listening.pending());
}

/// The best is on top when the answer comes at once. Once the reader can have
/// looked at the list, the row they see highlighted keeps its place and the
/// best come right after it.
#[test]
fn an_answer_ranks_the_chats_around_the_one_highlighted() {
    let directory = tempfile::tempdir().unwrap();
    let titles = ["Sweep warnings", "Port a rewrite", "Part of the plan"];
    let mut app = searching(directory.path(), &titles);
    let chosen = |app: &Cagents| app.resume_ui.selected_row().unwrap().title.clone();
    let told = |title| said_in(&app, title, 1, "ask claude");
    let (port, part) = (told(titles[1]), told(titles[2]));
    let late = part.clone();
    // The agent of all three.
    let _ = app.update_resume(Action::Query("claude".into()));
    assert_eq!(listed(&app), titles);
    // At once, however slow the test runs.
    app.resume_ui.listening.typed = Some(Instant::now() + std::time::Duration::from_secs(60));
    hears(&mut app, vec![part.clone()], true);
    assert_eq!(listed(&app), [titles[2], titles[0], titles[1]]);
    assert_eq!(chosen(&app), titles[2]);

    hears(&mut app, vec![port.clone(), part], true);
    assert_eq!(listed(&app), [titles[2], titles[1], titles[0]]);
    assert_eq!(chosen(&app), titles[2]);
    press(&mut app, keyboard::key::Named::ArrowDown);
    press(&mut app, keyboard::key::Named::ArrowDown);
    hears(&mut app, vec![port.clone()], false);
    assert_eq!(listed(&app), [titles[1], titles[2], titles[0]]);
    assert_eq!(chosen(&app), titles[0]);

    // An answer that took long finds the reader looking at the list.
    let _ = app.update_resume(Action::Query("claud".into()));
    assert_eq!(chosen(&app), titles[1]);
    app.resume_ui.listening.typed = None;
    hears(&mut app, vec![late], false);
    assert_eq!(listed(&app), [titles[1], titles[2], titles[0]]);
    assert_eq!(chosen(&app), titles[1]);

    // Nor does a better match move it that is read, or listed by an agent,
    // after that.
    let selected = app.resume_ui.selection_to_keep();
    let found = found(directory.path(), "Claude's settings", 200);
    let row = Row::found(found, Provider::Claude, String::new(), "project".into());
    app.resume_ui.rows.push(row);
    app.resume_rows_changed(selected);
    assert_eq!(
        listed(&app),
        [titles[1], "Claude's settings", titles[2], titles[0]]
    );
    assert_eq!(chosen(&app), titles[1]);
}

/// Transcripts are read, and agents list their chats, on their own time. Once
/// the reader can have looked at the list, a better match among those comes
/// after the row they see highlighted, though they chose none.
#[test]
fn a_chat_read_later_leaves_the_highlighted_one_on_top() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = searching(directory.path(), &["Port a rewrite"]);
    app.resume_ui.seeds = Arc::from([saved(directory.path()).session]);
    app.resume_ui.seed_accounts = vec![String::new()];
    app.resume_ui.seed_homes = vec![(Account::system(Provider::Claude), None)];
    let generation = app.resume_ui.generation;
    let read = |app: &mut Cagents, title: &str, at| {
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::Found {
                conversations: vec![found(directory.path(), title, at)],
                keys: Vec::new(),
                titles: Vec::new(),
                matched: Vec::new(),
                read: 1,
            },
        ));
    };
    for query in ["claude", "c"] {
        let _ = app.update_resume(Action::Query(query.into()));
        assert!(app.resume_ui.listening.typed.is_some());
    }
    let _ = app.update_resume(Action::Query("claude".into()));
    // At once, however slow the test runs.
    app.resume_ui.listening.typed = Some(Instant::now() + std::time::Duration::from_secs(60));
    read(&mut app, "Claude's settings", 200);
    assert_eq!(listed(&app), ["Claude's settings", "Port a rewrite"]);

    // One just listed has not been looked at, whenever they typed.
    app.resume_ui.listening.typed = None;
    app.resume_ui.top.as_mut().unwrap().1 = Instant::now() + std::time::Duration::from_secs(60);
    read(&mut app, "Claude", 300);
    assert_eq!(listed(&app)[0], "Claude");

    app.resume_ui.top = None;
    read(&mut app, "Claude 5", 400);
    assert_eq!(
        listed(&app),
        ["Claude", "Claude 5", "Claude's settings", "Port a rewrite"]
    );
    assert_eq!(app.resume_ui.selected_row().unwrap().title, "Claude");
}

/// The next process of a window reads its transcripts anew. The chat that was
/// highlighted is so again once it is found, however long another has been on
/// top by then.
#[test]
fn the_chat_highlighted_before_waits_until_it_is_found() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = searching(directory.path(), &["Claude's settings"]);
    app.resume_ui.seeds = Arc::from([saved(directory.path()).session]);
    app.resume_ui.seed_accounts = vec![String::new()];
    app.resume_ui.seed_homes = vec![(Account::system(Provider::Claude), None)];
    let generation = app.resume_ui.generation;
    let _ = app.update_resume(Action::Query("claude".into()));
    let highlighted = found(directory.path(), "Claude's tests", 100);
    app.resume_ui.returning = Some(
        serde_json::from_value(serde_json::json!({ "conversation": highlighted.id() })).unwrap(),
    );
    for found in [found(directory.path(), "Claude", 300), highlighted] {
        app.resume_ui.listening.typed = None;
        app.resume_ui.top = None;
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::Found {
                conversations: vec![found],
                keys: Vec::new(),
                titles: Vec::new(),
                matched: Vec::new(),
                read: 1,
            },
        ));
    }
    assert_eq!(listed(&app).len(), 3);
    assert_eq!(
        app.resume_ui.selected_row().unwrap().title,
        "Claude's tests"
    );
}

/// While the reopened picker is still waiting for the conversation that was
/// highlighted in the window's last process, no other match is highlighted and
/// Enter resumes nothing; once that conversation arrives, it is highlighted
/// and Enter resumes it.
#[test]
fn awaiting_the_returning_chat_highlights_nothing_and_ignores_enter_until_it_arrives() {
    let directory = tempfile::tempdir().unwrap();
    let seed = antigravity_seed(directory.path());
    let saved_chat = SavedConversation {
        title: "Saved Claude chat".into(),
        updated_at_unix_ms: 30,
        ..saved(directory.path())
    };
    let newest = conversation(OUTSIDE, directory.path(), "Newest", 40);
    let target = conversation(ANOTHER, directory.path(), "Earlier", 20);

    let mut previous = crate::app::tests::context_inspector_test_app(false);
    previous.account_ui.registry_ready = true;
    let generation = reopen(&mut previous);
    let _ = previous.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![saved_chat.clone()], vec![seed.clone()]),
    ));
    listened(
        &mut previous,
        Some(vec![newest.clone(), target.clone()]),
        &[],
    );
    let _ = previous.update_resume(Action::Indexed(generation, Progress::Finished));
    press(&mut previous, keyboard::key::Named::ArrowDown);
    press(&mut previous, keyboard::key::Named::ArrowDown);
    assert_eq!(previous.resume_ui.selected_row().unwrap().title, "Earlier");
    let kept = previous.kept_resume().unwrap();

    let mut next = crate::app::tests::context_inspector_test_app(false);
    next.account_ui.registry_ready = true;
    drop(next.reopen_resume(kept));
    let generation = next.resume_ui.generation;

    // A saved chat arrives while indexing and the agent listing are still in
    // flight. It must neither be highlighted nor resumed by Enter.
    let _ = next.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![saved_chat], vec![seed]),
    ));
    assert_eq!(next.resume_ui.visible.len(), 1);
    assert!(next.resume_ui.awaits_returning());
    assert_eq!(next.resume_ui.selected_index(), None);
    assert!(next.resume_ui.selected_row().is_none());
    assert_eq!(next.update_resume(Action::Submit).units(), 0);
    assert!(next.resume_ui.open);
    assert!(next.workspace.focused().is_none());

    // Local indexing finishes, but the agent has not answered yet.
    let _ = next.update_resume(Action::Indexed(generation, Progress::Finished));
    assert!(next.resume_ui.awaits_returning());
    assert_eq!(next.resume_ui.selected_index(), None);
    assert!(next.resume_ui.selected_row().is_none());
    assert_eq!(next.update_resume(Action::Submit).units(), 0);
    assert!(next.resume_ui.open);

    // Once the returning conversation arrives, it is highlighted and Enter
    // resumes it.
    listened(&mut next, Some(vec![newest, target]), &[]);
    assert!(!next.resume_ui.awaits_returning());
    assert!(next.resume_ui.returning.is_none());
    assert_eq!(next.resume_ui.selected_index(), Some(2));
    assert_eq!(next.resume_ui.selected_row().unwrap().title, "Earlier");
    let _ = next.update_resume(Action::Submit);
    assert!(!next.resume_ui.open);
    let opened = next.card_state(next.workspace.focused().unwrap()).unwrap();
    let CardKind::Chat(session) = &opened.kind else {
        panic!("submitting opens a conversation");
    };
    assert_eq!(session.launch.provider, Provider::Antigravity);
    assert_eq!(session.launch.session_id.as_deref(), Some(ANOTHER));
}

/// If listing finishes without the conversation that was highlighted before,
/// the picker falls back to the best match and Enter resumes it normally.
#[test]
fn when_listing_finishes_without_the_returning_chat_the_best_match_is_highlighted() {
    let directory = tempfile::tempdir().unwrap();
    let seed = antigravity_seed(directory.path());
    let saved_chat = SavedConversation {
        title: "Saved Claude chat".into(),
        updated_at_unix_ms: 30,
        ..saved(directory.path())
    };
    let newest = conversation(OUTSIDE, directory.path(), "Newest", 40);
    let gone = conversation(ANOTHER, directory.path(), "Gone", 20);

    let mut previous = crate::app::tests::context_inspector_test_app(false);
    previous.account_ui.registry_ready = true;
    let generation = reopen(&mut previous);
    let _ = previous.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![saved_chat.clone()], vec![seed.clone()]),
    ));
    listened(&mut previous, Some(vec![newest.clone(), gone]), &[]);
    let _ = previous.update_resume(Action::Indexed(generation, Progress::Finished));
    press(&mut previous, keyboard::key::Named::ArrowDown);
    press(&mut previous, keyboard::key::Named::ArrowDown);
    assert_eq!(previous.resume_ui.selected_row().unwrap().title, "Gone");
    let kept = previous.kept_resume().unwrap();

    let mut next = crate::app::tests::context_inspector_test_app(false);
    next.account_ui.registry_ready = true;
    drop(next.reopen_resume(kept));
    let generation = next.resume_ui.generation;
    let _ = next.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![saved_chat], vec![seed]),
    ));
    assert_eq!(next.resume_ui.selected_index(), None);
    assert_eq!(next.update_resume(Action::Submit).units(), 0);
    assert!(next.resume_ui.open);

    // Indexing and agent listing both finish without the returning chat.
    let _ = next.update_resume(Action::Indexed(generation, Progress::Finished));
    assert_eq!(next.resume_ui.selected_index(), None);
    listened(&mut next, Some(vec![newest]), &[]);
    assert!(!next.resume_ui.awaits_returning());
    assert!(next.resume_ui.returning.is_none());
    assert_eq!(next.resume_ui.selected_index(), Some(0));
    assert_eq!(next.resume_ui.selected_row().unwrap().title, "Newest");
    let _ = next.update_resume(Action::Submit);
    assert!(!next.resume_ui.open);
    let opened = next.card_state(next.workspace.focused().unwrap()).unwrap();
    let CardKind::Chat(session) = &opened.kind else {
        panic!("submitting opens a conversation");
    };
    assert_eq!(session.launch.session_id.as_deref(), Some(OUTSIDE));

    // A reopened search also waits for the daemon's message search before
    // falling back to the best match.
    let mut searched = searching(directory.path(), &["Migration notes"]);
    let _ = searched.update_resume(Action::Query("migration".into()));
    searched.resume_ui.returning =
        Some(serde_json::from_value(serde_json::json!({ "conversation": ANOTHER })).unwrap());
    assert!(searched.resume_ui.awaits_returning());
    assert_eq!(searched.resume_ui.selected_index(), None);
    assert!(searched.resume_ui.selected_row().is_none());
    hears(&mut searched, Vec::new(), false);
    assert!(!searched.resume_ui.awaits_returning());
    assert!(searched.resume_ui.returning.is_none());
    assert_eq!(searched.resume_ui.selected_index(), Some(0));
    assert_eq!(
        searched.resume_ui.selected_row().unwrap().title,
        "Migration notes"
    );
}

/// Moving with the keyboard, hovering a row, editing the query, or changing
/// reach immediately stops waiting for the returning conversation and restores
/// normal highlight and Enter behavior.
#[test]
fn user_actions_cancel_waiting_for_the_returning_chat() {
    use keyboard::key::Named::{ArrowDown, ArrowUp};

    let directory = tempfile::tempdir().unwrap();
    let first = SavedConversation {
        title: "First chat".into(),
        updated_at_unix_ms: 40,
        ..saved(directory.path())
    };
    let mut second = saved(directory.path());
    second.title = "Second chat".into();
    second.updated_at_unix_ms = 20;
    second.session.launch.session_id = Some(KNOWN.into());

    let awaiting = |scope: Option<Scope>| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.account_ui.registry_ready = true;
        let kept: kept::KeptResume = serde_json::from_value(serde_json::json!({
            "scope": scope,
            "chosen": { "conversation": ANOTHER },
        }))
        .unwrap();
        drop(app.reopen_resume(kept));
        let generation = app.resume_ui.generation;
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::saved(vec![first.clone(), second.clone()], Vec::new()),
        ));
        assert!(app.resume_ui.awaits_returning());
        assert_eq!(app.resume_ui.selected_index(), None);
        assert!(app.resume_ui.selected_row().is_none());
        app
    };

    // ArrowDown highlights the first row rather than skipping it.
    let mut app = awaiting(None);
    press(&mut app, ArrowDown);
    assert!(app.resume_ui.returning.is_none());
    assert_eq!(app.resume_ui.selected_index(), Some(0));
    assert_eq!(app.resume_ui.selected_row().unwrap().card, first.card);
    let _ = app.update_resume(Action::Submit);
    assert!(!app.resume_ui.open);
    assert_eq!(
        match &app
            .card_state(app.workspace.focused().unwrap())
            .unwrap()
            .kind
        {
            CardKind::Chat(session) => session.launch.session_id.as_deref(),
            _ => None,
        },
        first.session.launch.session_id.as_deref()
    );

    // ArrowUp starts from the last row.
    let mut app = awaiting(None);
    press(&mut app, ArrowUp);
    assert!(app.resume_ui.returning.is_none());
    assert_eq!(app.resume_ui.selected_index(), Some(1));
    assert_eq!(app.resume_ui.selected_row().unwrap().card, second.card);
    let _ = app.update_resume(Action::Submit);
    assert!(!app.resume_ui.open);
    assert_eq!(
        match &app
            .card_state(app.workspace.focused().unwrap())
            .unwrap()
            .kind
        {
            CardKind::Chat(session) => session.launch.session_id.as_deref(),
            _ => None,
        },
        Some(KNOWN)
    );

    // Pointing at a row highlights it immediately.
    let mut app = awaiting(None);
    let _ = app.update_resume(Action::Point(1, second.card));
    assert!(app.resume_ui.returning.is_none());
    assert_eq!(app.resume_ui.selected_index(), Some(1));
    assert_eq!(app.resume_ui.selected_row().unwrap().card, second.card);
    let _ = app.update_resume(Action::Submit);
    assert!(!app.resume_ui.open);

    // Editing the query restores best-match highlighting immediately.
    let mut app = awaiting(None);
    let _ = app.update_resume(Action::Query("second".into()));
    assert!(app.resume_ui.returning.is_none());
    assert_eq!(app.resume_ui.selected_index(), Some(0));
    assert_eq!(app.resume_ui.selected_row().unwrap().card, second.card);
    let _ = app.update_resume(Action::Submit);
    assert!(!app.resume_ui.open);

    // Changing reach restores best-match highlighting immediately.
    let scope = Scope {
        reach: Reach::Project,
        project: "project".into(),
        roots: vec![directory.path().to_path_buf()],
        worktree: None,
        ..Scope::default()
    };
    let mut app = awaiting(Some(scope));
    let _ = app.update_resume(Action::Reach(Reach::Everywhere));
    assert!(app.resume_ui.returning.is_none());
    assert_eq!(app.resume_ui.selected_index(), Some(0));
    assert_eq!(app.resume_ui.selected_row().unwrap().card, first.card);
}

/// When the daemon's message search fails on a reopened query, the picker
/// stops waiting for the carried selection and falls back to the best local
/// match so Enter works instead of stranding the user.
#[test]
fn failed_message_search_falls_back_to_the_best_local_match() {
    let directory = tempfile::tempdir().unwrap();
    let local = SavedConversation {
        title: "Migration notes".into(),
        updated_at_unix_ms: 40,
        ..saved(directory.path())
    };
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.account_ui.registry_ready = true;
    let kept: kept::KeptResume = serde_json::from_value(serde_json::json!({
        "query": "migration",
        "chosen": { "conversation": ANOTHER },
    }))
    .unwrap();
    drop(app.reopen_resume(kept));
    let generation = app.resume_ui.generation;
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![local.clone()], Vec::new()),
    ));
    let _ = app.update_resume(Action::Indexed(generation, Progress::Finished));
    assert!(app.resume_ui.awaits_returning());
    assert_eq!(app.resume_ui.selected_index(), None);
    assert_eq!(app.update_resume(Action::Submit).units(), 0);
    assert!(app.resume_ui.open);

    let question = app.resume_ui.listening.question();
    let _ = app.update_resume(Action::Heard(question, Err(Unheard::Failed)));
    assert!(app.resume_ui.listening.pending());
    assert!(!app.resume_ui.listening.searching());
    assert!(!app.resume_ui.awaits_returning());
    assert!(app.resume_ui.returning.is_none());
    assert_eq!(app.resume_ui.selected_index(), Some(0));
    assert_eq!(app.resume_ui.selected_row().unwrap().card, local.card);

    let _ = app.update_resume(Action::Submit);
    assert!(!app.resume_ui.open);
    let opened = app.card_state(app.workspace.focused().unwrap()).unwrap();
    let CardKind::Chat(session) = &opened.kind else {
        panic!("submitting opens a conversation");
    };
    assert_eq!(session.launch.session_id, local.session.launch.session_id);
}

/// Opening the picker when startup account discovery is idle, or having that
/// discovery fail without setting `registry_ready`, does not strand
/// `accounts_unread` or prevent falling back to the best match.
#[test]
fn failed_or_idle_account_discovery_does_not_strand_the_returning_highlight() {
    let directory = tempfile::tempdir().unwrap();
    let local = SavedConversation {
        title: "Saved chat".into(),
        updated_at_unix_ms: 40,
        ..saved(directory.path())
    };
    let kept = || -> kept::KeptResume {
        serde_json::from_value(serde_json::json!({
            "chosen": { "conversation": ANOTHER },
        }))
        .unwrap()
    };

    // Idle discovery (`!registry_ready && !discovery_running`): does not wait
    // for accounts that aren't being read.
    let mut idle = crate::app::tests::context_inspector_test_app(false);
    assert!(!idle.account_ui.registry_ready);
    assert!(!idle.account_ui.looking_for_test());
    drop(idle.reopen_resume(kept()));
    assert!(!idle.resume_ui.accounts_unread);
    let generation = idle.resume_ui.generation;
    let _ = idle.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![local.clone()], Vec::new()),
    ));
    let _ = idle.update_resume(Action::Indexed(generation, Progress::Finished));
    assert!(!idle.resume_ui.awaits_returning());
    assert_eq!(idle.resume_ui.selected_index(), Some(0));
    assert_eq!(idle.resume_ui.selected_row().unwrap().card, local.card);

    // Local startup discovery failing (`Loaded { registry: Err(_), provisional: true }`)
    // clears `accounts_unread` immediately even when PATH follow-up runs.
    let mut failed_local = crate::app::tests::context_inspector_test_app(false);
    drop(failed_local.load_accounts());
    assert!(failed_local.account_ui.reading_registry());
    drop(failed_local.reopen_resume(kept()));
    assert!(failed_local.resume_ui.accounts_unread);
    let generation = failed_local.resume_ui.generation;
    let _ = failed_local.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![local.clone()], Vec::new()),
    ));
    let _ = failed_local.update_resume(Action::Indexed(generation, Progress::Finished));
    assert!(failed_local.resume_ui.awaits_returning());
    assert_eq!(failed_local.resume_ui.selected_index(), None);
    assert_eq!(failed_local.update_resume(Action::Submit).units(), 0);

    failed_local.fail_startup_registry_read_for_test(true);
    assert!(!failed_local.account_ui.registry_ready);
    assert!(!failed_local.resume_ui.accounts_unread);
    assert!(!failed_local.resume_ui.awaits_returning());
    assert!(failed_local.resume_ui.returning.is_none());
    assert_eq!(failed_local.resume_ui.selected_index(), Some(0));
    assert_eq!(
        failed_local.resume_ui.selected_row().unwrap().card,
        local.card
    );
    let _ = failed_local.update_resume(Action::Submit);
    assert!(!failed_local.resume_ui.open);

    // Remote startup discovery failing (`RemoteLoaded(_, Err(_))`) also clears
    // `accounts_unread` and falls back cleanly.
    let mut failed_remote = crate::app::tests::context_inspector_test_app(false);
    drop(failed_remote.load_accounts());
    drop(failed_remote.reopen_resume(kept()));
    let generation = failed_remote.resume_ui.generation;
    let _ = failed_remote.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![local.clone()], Vec::new()),
    ));
    let _ = failed_remote.update_resume(Action::Indexed(generation, Progress::Finished));
    assert!(failed_remote.resume_ui.awaits_returning());
    assert_eq!(failed_remote.resume_ui.selected_index(), None);

    let discovery = failed_remote.account_ui.discovery_generation_for_test();
    drop(failed_remote.update(Message::AccountUi(
        super::super::account_ui::Action::RemoteLoaded(discovery, Err("device unavailable".into())),
    )));
    assert!(!failed_remote.resume_ui.accounts_unread);
    assert!(!failed_remote.resume_ui.awaits_returning());
    assert_eq!(failed_remote.resume_ui.selected_index(), Some(0));
    assert_eq!(
        failed_remote.resume_ui.selected_row().unwrap().card,
        local.card
    );
}

/// What was found stays listed while the daemon can't be asked.
#[test]
fn a_question_that_failed_keeps_what_was_heard() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = searching(directory.path(), &["Sweep warnings", "Port a rewrite"]);
    let _ = app.update_resume(Action::Query("clause".into()));
    let told = said_in(&app, "Port a rewrite", 1, "a clause");
    hears(&mut app, vec![told.clone()], true);
    let question = app.resume_ui.listening.question();
    let _ = app.update_resume(Action::Heard(question, Err(Unheard::Failed)));
    assert_eq!(listed(&app), ["Port a rewrite"]);
    assert_eq!(app.resume_unlisted().len(), 1);
    hears(&mut app, vec![told], false);
    assert_eq!(listed(&app), ["Port a rewrite"]);
    assert!(app.resume_unlisted().is_empty());
}

#[test]
fn a_search_that_could_not_hear_everything_says_so() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = searching(directory.path(), &["Sweep warnings"]);
    let _ = app.update_resume(Action::Query("sweep".into()));
    let question = app.resume_ui.listening.question();
    let _ = app.update_resume(Action::Heard(question, Err(Unheard::Outdated)));
    assert_eq!(listed(&app), ["Sweep warnings"]);
    assert_eq!(
        app.resume_unlisted(),
        [
            "Only titles and excerpts were searched. This computer's cagents service is older \
             than this window and can't search every message."
        ]
    );
    let _ = app.update_resume(Action::Query(String::new()));
    assert!(app.resume_unlisted().is_empty(), "nothing is searched");

    let _ = app.update_resume(Action::Query("sweep".into()));
    let question = app.resume_ui.listening.question();
    let _ = app.update_resume(Action::Heard(question, Err(Unheard::Failed)));
    assert_eq!(
        app.resume_unlisted(),
        ["Messages couldn't be searched just now. Trying again…"]
    );
    assert!(
        app.resume_ui.listening.question() > question,
        "it is asked again"
    );

    let _ = app.update_resume(Action::Query("sweep warnings".into()));
    let question = app.resume_ui.listening.question();
    let failed = Messages {
        failed: true,
        ..Messages::default()
    };
    let _ = app.update_resume(Action::Heard(question, Ok(failed)));
    assert_eq!(
        app.resume_unlisted(),
        ["Some messages couldn't be searched, so chats may be missing."]
    );
}

#[test]
fn ages_and_sizes_read_at_a_glance() {
    let now = 1_800_000_000_000;
    let minute = 60_000;
    let age = |at| age(now, at).unwrap().text;
    assert_eq!(age(now - 20_000), "Just now");
    assert_eq!(age(now - 5 * minute), "5 min ago");
    assert_eq!(age(now - 3 * 60 * minute), "3 hours ago");
    assert_eq!(age(now + minute), "Just now", "a clock behind the file");
    assert_eq!(chat::approximate_size(512), "512 B");
    assert_eq!(chat::approximate_size(12_300), "12.3 KB");
    assert_eq!(chat::approximate_size(220_000_000), "220 MB");
    assert_eq!(messages(1), "1 message");
    assert_eq!(messages(42), "42 messages");
}

/// Saved conversations are listed before any history is read; a found
/// copy of one only lends it the provider's title; and the newest found
/// arrive first and alone.
#[test]
fn indexing_lists_saved_conversations_first_and_found_ones_newest_first() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("claude");
    let account = crate::account::Account {
        provider: Provider::Claude,
        home: crate::account::AccountHome::Linked {
            key: uuid::Uuid::new_v4(),
            path: home.clone(),
        },
    };
    let seed = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.path().into(),
        &account,
    )
    .unwrap();
    let projects = provider_root(&seed).join("projects/project");
    std::fs::create_dir_all(&projects).unwrap();
    let ids = (0..FIRST_BATCH + 2)
        .map(|_| uuid::Uuid::new_v4().to_string())
        .collect::<Vec<_>>();
    for (age, id) in ids.iter().enumerate() {
        let path = projects.join(format!("{id}.jsonl"));
        std::fs::write(
            &path,
            format!(
                "{}\n",
                serde_json::json!({"type":"user","sessionId":id,"cwd":root.path(),"message":{"content":format!("Review prompt {age}")}})
            ),
        )
        .unwrap();
        let modified = std::time::SystemTime::now() - Duration::from_secs(age as u64 * 60);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }
    let mut entry = saved(root.path());
    entry.session = seed.clone();
    entry.session.launch.session_id = Some(ids[1].clone());
    entry.title = Provider::Claude.chat_title().into();
    // One cagents already named keeps its name over a first message.
    let mut named = saved(root.path());
    named.session = seed.clone();
    named.session.launch.session_id = Some(ids[3].clone());
    named.title = "Flaky tests".into();
    let mut progress = Vec::new();
    index(
        Ok(vec![entry.clone(), named]),
        &HashSet::new(),
        vec![(seed, account)],
        Histories::Local(Default::default(), None),
        Vec::new(),
        &AtomicBool::new(false),
        |step| {
            progress.push(step);
            true
        },
    );
    let Progress::Saved { entries, .. } = &progress[0] else {
        panic!("saved conversations come first")
    };
    assert_eq!(entries.len(), 2);
    assert!(matches!(progress[1], Progress::Counted(count) if count == ids.len()));
    let Progress::Found {
        conversations,
        keys,
        titles,
        matched,
        read,
    } = &progress[2]
    else {
        panic!("the newest conversations come next")
    };
    assert_eq!(*read, FIRST_BATCH);
    assert_eq!(conversations.len(), FIRST_BATCH - 2);
    assert_eq!(keys.len(), conversations.len());
    assert_eq!(conversations[0].id(), ids[0]);
    assert_eq!(conversations[1].id(), ids[2]);
    assert_eq!(titles, &[(entry.card, "Review prompt 1".to_owned())]);
    // Both saved conversations learn what their transcripts say.
    assert_eq!(matched.len(), 2);
    let Progress::Found { read, .. } = &progress[3] else {
        panic!("the rest follow")
    };
    assert_eq!(*read, ids.len());
    // Nobody listening stops indexing at once.
    let mut steps = 0;
    index(
        Ok(Vec::new()),
        &HashSet::new(),
        Vec::new(),
        Histories::Local(Default::default(), None),
        Vec::new(),
        &AtomicBool::new(false),
        |_| {
            steps += 1;
            false
        },
    );
    assert_eq!(steps, 1);
}

const OUTSIDE: &str = "61d4342c-6107-4eeb-9f69-bd7ce741ea0d";
const KNOWN: &str = "0b5f3c1e-2d4a-4f6b-8c7d-9e0f1a2b3c4d";
const ANOTHER: &str = "1c6a4d2f-3e5b-4a7c-9d8e-0f1a2b3c4d5e";
const LATER: &str = "2d7b5e3a-4f6c-4b8d-8e9f-1a2b3c4d5e6f";
const KEPT: &str = "3e8c6f4b-5a7d-4c9e-9f0a-2b3c4d5e6f7a";

/// What Antigravity answers when asked for its conversations.
fn listened(app: &mut Cagents, listed: Option<Vec<Listed>>, held: &[&str]) {
    answered(app, listed.map(|listed| Ok(Some(listed))), held);
}

fn answered(
    app: &mut Cagents,
    listed: Option<Result<Option<Vec<Listed>>, Unlisted>>,
    held: &[&str],
) {
    let account = crate::account::Account::system(Provider::Antigravity).id();
    let _ = app.update_resume(Action::Listed(Box::new(Listened {
        account,
        listed,
        held: held.iter().map(|id| (*id).to_owned()).collect(),
        missing: Vec::new(),
        unreached: None,
    })));
}

fn conversation(id: &str, directory: &Path, title: &str, updated_at_unix_ms: i64) -> Listed {
    Listed {
        id: id.into(),
        directory: directory.into(),
        title: Some(title.into()),
        updated_at_unix_ms: Some(updated_at_unix_ms),
    }
}

fn antigravity_seed(directory: &Path) -> chat::Session {
    chat::fresh_session(
        Provider::Antigravity,
        TerminalId::new(),
        directory.into(),
        &crate::account::Account::system(Provider::Antigravity),
    )
    .unwrap()
}

/// Opens the picker afresh, as `open_resume` does, without its indexer.
fn reopen(app: &mut Cagents) -> u64 {
    let state = &mut app.resume_ui;
    state.open = true;
    state.generation += 1;
    state.rows.clear();
    state.reset_row_indices();
    state.visible.clear();
    state.selected = None;
    state.asking.clear();
    state.seed_homes.clear();
    state.hidden = None;
    state.generation
}

fn listed_titles(app: &Cagents) -> Vec<(&str, bool)> {
    let state = &app.resume_ui;
    state
        .visible
        .iter()
        .map(|&index| (state.rows[index].title.as_str(), state.rows[index].held))
        .collect()
}

fn picker_with_stale_listing(directory: &Path) -> (Cagents, Vec<Listed>, SavedConversation) {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let seed = antigravity_seed(directory);
    let generation = reopen(&mut app);
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(Vec::new(), vec![seed.clone()]),
    ));
    let listing = vec![
        conversation(OUTSIDE, directory, "Newest", 40),
        conversation(ANOTHER, directory, "Earlier", 20),
        conversation(KEPT, directory, "Oldest", 10),
    ];
    listened(&mut app, Some(listing.clone()), &[]);
    let account = Account::system(Provider::Antigravity).id();
    app.resume_ui.listings.get_mut(&account).unwrap().at =
        Some(std::time::Instant::now() - LISTING_FRESH);

    let other = SavedConversation {
        title: "Claude conversation".into(),
        updated_at_unix_ms: 30,
        ..saved(directory)
    };
    let generation = reopen(&mut app);
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![other.clone()], vec![seed]),
    ));
    assert_eq!(app.resume_ui.asking, [0]);
    assert_eq!(
        listed_titles(&app),
        [
            ("Newest", false),
            ("Claude conversation", false),
            ("Earlier", false),
            ("Oldest", false),
        ]
    );
    (app, listing, other)
}

#[test]
fn refresh_keeps_the_selected_conversation_as_the_submit_target() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, listing, other) = picker_with_stale_listing(directory.path());
    press(&mut app, keyboard::key::Named::ArrowDown);
    let selected = |app: &Cagents| app.resume_ui.selected_row().unwrap().card;
    assert_eq!(selected(&app), other.card);

    listened(&mut app, Some(listing), &[]);

    assert_eq!(selected(&app), other.card);
    let _ = app.update_resume(Action::Submit);
    assert!(!app.resume_ui.open);
    let opened = app.card_state(app.workspace.focused().unwrap()).unwrap();
    let CardKind::Chat(session) = &opened.kind else {
        panic!("submitting opens a conversation");
    };
    assert_eq!(session.launch.provider, Provider::Claude);
    assert_eq!(session.launch.session_id, other.session.launch.session_id);
}

#[test]
fn refresh_keeps_the_first_conversation_chosen_with_the_keyboard() {
    use keyboard::key::Named::{ArrowDown, ArrowUp};

    let directory = tempfile::tempdir().unwrap();
    let (mut app, mut listing, other) = picker_with_stale_listing(directory.path());
    let newer = listing.remove(0);
    listened(&mut app, Some(listing.clone()), &[]);
    assert_eq!(app.resume_ui.row_at(0).unwrap().card, other.card);
    press(&mut app, ArrowDown);
    press(&mut app, ArrowUp);

    listing.push(newer);
    listened(&mut app, Some(listing), &[]);

    assert_eq!(app.resume_ui.row_at(0).unwrap().title, "Newest");
    assert_eq!(app.resume_ui.selected_row().unwrap().card, other.card);
    let _ = app.update_resume(Action::Submit);
    assert!(!app.resume_ui.open);
    let opened = app.card_state(app.workspace.focused().unwrap()).unwrap();
    let CardKind::Chat(session) = &opened.kind else {
        panic!("submitting opens a conversation");
    };
    assert_eq!(session.launch.session_id, other.session.launch.session_id);
}

#[test]
fn refresh_keeps_the_pointed_conversation_when_it_is_saved() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, mut listing, _) = picker_with_stale_listing(directory.path());
    let listed_card = app.resume_ui.row_at(0).unwrap().card;
    let _ = app.update_resume(Action::Point(0, listed_card));

    listing.push(conversation(LATER, directory.path(), "Later", 50));
    listened(&mut app, Some(listing), &[]);

    assert_eq!(app.resume_ui.row_at(0).unwrap().title, "Later");
    assert_eq!(app.resume_ui.selected_row().unwrap().card, listed_card);

    let seed = app.resume_ui.seeds[0].clone();
    let mut session = seed.clone();
    session.launch.session_id = Some(OUTSIDE.into());
    let entry = SavedConversation {
        card: CardId::new(),
        title: "Saved chat".into(),
        session,
        open: false,
        updated_at_unix_ms: 40,
    };
    let generation = app.resume_ui.generation;
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![entry.clone()], vec![seed]),
    ));

    assert!(app.resume_ui.rows.iter().all(|row| row.card != listed_card));
    assert_eq!(app.resume_ui.row_at(0).unwrap().title, "Later");
    assert_eq!(app.resume_ui.selected_row().unwrap().card, entry.card);
}

#[test]
fn refresh_selects_the_best_match_when_the_selected_conversation_disappears() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, mut listing, _) = picker_with_stale_listing(directory.path());
    press(&mut app, keyboard::key::Named::ArrowDown);
    press(&mut app, keyboard::key::Named::ArrowDown);
    assert_eq!(app.resume_ui.selected_row().unwrap().title, "Earlier");

    listing.retain(|conversation| conversation.id != ANOTHER);
    listened(&mut app, Some(listing), &[]);

    assert_eq!(
        listed_titles(&app),
        [
            ("Newest", false),
            ("Claude conversation", false),
            ("Oldest", false)
        ]
    );
    assert_eq!(app.resume_ui.selected_row().unwrap().title, "Newest");
}

/// Antigravity's conversations are listed as it lists them, those
/// started outside cagents too; one cagents saved goes by the name the
/// agent gives it; and only one something holds is said to run, however
/// recently any was active.
#[test]
fn an_agent_lists_its_conversations_and_says_which_are_held() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let generation = reopen(&mut app);
    let seed = antigravity_seed(directory.path());
    let mut known = SavedConversation {
        card: CardId::new(),
        title: Provider::Antigravity.chat_title().into(),
        session: seed.clone(),
        open: false,
        updated_at_unix_ms: 1_000,
    };
    known.session.launch.session_id = Some(KNOWN.into());
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![known.clone()], vec![seed.clone()]),
    ));
    assert_eq!(app.resume_ui.asking, [0]);
    assert_eq!(app.resume_asking().as_deref(), Some("Antigravity"));

    let now = chat::now_ms().unwrap() as i64;
    listened(
        &mut app,
        Some(vec![
            conversation(OUTSIDE, directory.path(), "From the terminal", now),
            conversation(
                KNOWN,
                directory.path(),
                "Filter environment variables",
                now - 1,
            ),
        ]),
        &[OUTSIDE],
    );
    assert!(app.resume_ui.asking.is_empty());
    assert_eq!(
        listed_titles(&app),
        [
            ("From the terminal", true),
            ("Filter environment variables", false),
        ]
    );
    let state = &app.resume_ui;
    assert!(matches!(state.rows[1].source, Source::Saved(_)));
    assert_eq!(state.rows[1].updated_at_unix_ms, now - 1);
    // Active this very moment, but held by nothing: no warning.
    assert_eq!(
        resume_warning(&state.rows[0], now, false, false).as_deref(),
        Some(
            "Antigravity is using this chat now, perhaps in another terminal. Resuming it may not work until that ends."
        )
    );
    assert_eq!(resume_warning(&state.rows[1], now, false, false), None);
    let outside = state.rows[0].card;

    // Asked again, the agent no longer lists one; the one it still
    // lists keeps its row.
    listened(
        &mut app,
        Some(vec![
            conversation(OUTSIDE, directory.path(), "From the terminal", now),
            conversation(ANOTHER, directory.path(), "Another", 500),
        ]),
        &[],
    );
    let state = &app.resume_ui;
    assert_eq!(state.rows.len(), 3);
    assert_eq!(state.rows[0].card, outside);
    assert!(!state.rows[0].held);
    let row = &state.rows[0];
    let Source::Listed { seed: 0, id } = &row.source else {
        panic!("a listed conversation resumes by its seed")
    };
    let session = catalog::resumed(&state.seeds[0], id, &row.directory, None).unwrap();
    assert_eq!(session.launch.session_id.as_deref(), Some(OUTSIDE));
    assert_eq!(session.launch.provider, Provider::Antigravity);
}

#[test]
fn muse_found_and_listed_conversations_deduplicate_in_either_order() {
    let directory = tempfile::tempdir().unwrap();
    let seed = chat::fresh_session(
        Provider::Muse,
        TerminalId::new(),
        directory.path().into(),
        &Account::system(Provider::Muse),
    )
    .unwrap();
    let muse_account = Account::system(Provider::Muse).id();
    let muse_found = |id: &str, title: &str, updated_at_unix_ms: i64| catalog::Found {
        seed: 0,
        path: directory.path().join("session.jsonl"),
        summary: Arc::new(scan::Summary {
            id: id.into(),
            directory: directory.path().into(),
            ..Default::default()
        }),
        title: title.into(),
        bytes: 128,
        titled: true,
        named: true,
        updated_at_unix_ms,
    };

    // Order 1: disk catalog finds the Muse session first, then ACP `session/list` arrives.
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let generation = reopen(&mut app);
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(Vec::new(), vec![seed.clone()]),
    ));
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::Found {
            conversations: vec![muse_found(OUTSIDE, "Refactor Muse parser", 1_000)],
            keys: Vec::new(),
            titles: Vec::new(),
            matched: Vec::new(),
            read: 1,
        },
    ));
    let card_before = app.resume_ui.rows[0].card;
    let _ = app.update_resume(Action::Listed(Box::new(Listened {
        account: muse_account.clone(),
        listed: Some(Ok(Some(vec![conversation(
            OUTSIDE,
            directory.path(),
            "Refactor Muse parser",
            2_000,
        )]))),
        held: HashSet::from([OUTSIDE.to_owned()]),
        missing: Vec::new(),
        unreached: None,
    })));
    assert_eq!(app.resume_ui.rows.len(), 1);
    assert!(matches!(app.resume_ui.rows[0].source, Source::Found(_)));
    assert_eq!(app.resume_ui.rows[0].card, card_before);
    assert!(app.resume_ui.rows[0].held);
    assert_eq!(app.resume_ui.rows[0].updated_at_unix_ms, 2_000);

    // Order 2: cached ACP `session/list` arrives first, then disk catalog `Progress::Found` arrives.
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let generation = reopen(&mut app);
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(Vec::new(), vec![seed]),
    ));
    let _ = app.update_resume(Action::Listed(Box::new(Listened {
        account: muse_account,
        listed: Some(Ok(Some(vec![conversation(
            OUTSIDE,
            directory.path(),
            "Refactor Muse parser",
            2_000,
        )]))),
        held: HashSet::from([OUTSIDE.to_owned()]),
        missing: Vec::new(),
        unreached: None,
    })));
    let listed_card = app.resume_ui.rows[0].card;
    assert!(matches!(
        app.resume_ui.rows[0].source,
        Source::Listed { .. }
    ));
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::Found {
            conversations: vec![muse_found(OUTSIDE, "Refactor Muse parser", 1_500)],
            keys: Vec::new(),
            titles: Vec::new(),
            matched: Vec::new(),
            read: 1,
        },
    ));
    assert_eq!(app.resume_ui.rows.len(), 1);
    assert!(matches!(app.resume_ui.rows[0].source, Source::Found(_)));
    assert_eq!(app.resume_ui.rows[0].card, listed_card);
    assert!(app.resume_ui.rows[0].held);
    assert_eq!(app.resume_ui.rows[0].updated_at_unix_ms, 2_000);
}

/// Opening the picker again while the agent is still being asked asks
/// no second one, and lists its answer when it comes; opening it again
/// soon after lists at once what it answered, asking only whether
/// something holds those conversations.
#[test]
fn an_agent_is_asked_once_however_often_the_picker_opens() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let seed = antigravity_seed(directory.path());
    let generation = reopen(&mut app);
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(Vec::new(), vec![seed.clone()]),
    ));
    assert_eq!(app.resume_ui.in_flight.len(), 1);
    let generation = reopen(&mut app);
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(Vec::new(), vec![seed.clone()]),
    ));
    assert_eq!(app.resume_ui.asking, [0]);
    assert_eq!(app.resume_ui.in_flight.len(), 1);
    listened(
        &mut app,
        Some(vec![conversation(LATER, directory.path(), "Later", 5_000)]),
        &[],
    );
    assert!(app.resume_ui.in_flight.is_empty());
    assert_eq!(listed_titles(&app), [("Later", false)]);

    let generation = reopen(&mut app);
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(Vec::new(), vec![seed]),
    ));
    assert!(app.resume_ui.asking.is_empty());
    assert!(app.resume_ui.in_flight.is_empty());
    assert_eq!(listed_titles(&app), [("Later", false)]);
    // Whether something holds them comes after.
    listened(&mut app, None, &[LATER]);
    assert_eq!(listed_titles(&app), [("Later", true)]);
    // Closed, the picker lists nothing more.
    app.resume_ui.open = false;
    app.resume_ui.rows.clear();
    listened(&mut app, None, &[]);
    assert!(app.resume_ui.rows.is_empty());
}

/// The conversation `/resume` was typed in is not listed, and a name the
/// reader gave one is not replaced by the agent's.
#[test]
fn a_listing_keeps_the_readers_conversation_and_names() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let seed = antigravity_seed(directory.path());
    let saved = |id: &str, title: &str| {
        let mut entry = SavedConversation {
            card: CardId::new(),
            title: title.into(),
            session: seed.clone(),
            open: false,
            updated_at_unix_ms: 1,
        };
        entry.session.launch.session_id = Some(id.into());
        entry
    };
    let here = saved(KNOWN, "Here");
    let renamed = saved(KEPT, "My name for it");
    app.chrome_ui
        .user_titles
        .insert(renamed.card, renamed.title.clone());
    let generation = reopen(&mut app);
    app.resume_ui.asked_from = Some(here.card);
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![here, renamed], vec![seed]),
    ));
    listened(
        &mut app,
        Some(vec![
            conversation(KNOWN, directory.path(), "The agent's name", 3),
            conversation(KEPT, directory.path(), "The agent's other name", 2),
        ]),
        &[],
    );
    assert_eq!(listed_titles(&app), [("My name for it", false)]);
}

/// An agent that cannot answer says so beside the list, in the reader's
/// terms, and keeps what it listed before; one not installed says
/// nothing.
#[test]
fn an_agent_that_cannot_list_says_why() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let generation = reopen(&mut app);
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(Vec::new(), vec![antigravity_seed(directory.path())]),
    ));
    answered(&mut app, Some(Ok(None)), &[]);
    assert!(app.resume_unlisted().is_empty());
    assert!(app.resume_ui.rows.is_empty());
    listened(
        &mut app,
        Some(vec![conversation(KEPT, directory.path(), "Kept", 1)]),
        &[],
    );
    answered(&mut app, Some(Err(Unlisted::Failed)), &[]);
    assert_eq!(app.resume_ui.rows.len(), 1);
    assert_eq!(
        app.resume_unlisted(),
        ["Antigravity did not list its chats, so these are the ones it listed before."]
    );
    answered(&mut app, Some(Err(Unlisted::SignedOut)), &[]);
    assert_eq!(
        app.resume_unlisted(),
        ["Sign in to Antigravity to list its chats here."]
    );
    // A device that could not be asked is not the agent's failure: it
    // says so, keeps the rows and is asked again next time.
    let unreached = "Lost the connection to build-server while listing its chats.";
    let account = crate::account::Account::system(Provider::Antigravity).id();
    app.resume_ui.in_flight.insert(account.clone());
    let _ = app.update_resume(Action::Listed(Box::new(Listened {
        account: account.clone(),
        listed: None,
        held: HashSet::new(),
        missing: Vec::new(),
        unreached: Some(unreached.into()),
    })));
    assert_eq!(app.resume_ui.rows.len(), 1);
    assert_eq!(app.resume_unlisted(), [unreached]);
    assert!(!app.resume_ui.in_flight.contains(&account));
    // Nor is it said twice when the listing failed the same way.
    app.resume_ui.error = Some(unreached.into());
    assert!(app.resume_unlisted().is_empty());
}

fn found(directory: &Path, title: &str, updated_at_unix_ms: i64) -> catalog::Found {
    catalog::Found {
        seed: 0,
        path: directory.join("transcript.jsonl"),
        summary: Arc::new(scan::Summary {
            id: uuid::Uuid::new_v4().to_string(),
            directory: directory.into(),
            ..Default::default()
        }),
        title: title.into(),
        bytes: 0,
        titled: true,
        named: true,
        updated_at_unix_ms,
    }
}

fn provider_root(seed: &chat::Session) -> PathBuf {
    seed.launch
        .provider
        .session_root(&seed.launch.recipe)
        .unwrap()
}

#[test]
fn pointing_at_a_row_selects_it_and_leaving_keeps_preview_and_highlight_together() {
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse};
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    for index in 0..20 {
        let mut entry = saved(std::path::Path::new("/fixture"));
        entry.title = format!("Row {index}");
        app.resume_ui
            .rows
            .push(Row::saved(entry, "Fixture".into(), "fixture".into()));
    }
    app.resume_ui.visible = (0..20).collect();
    let mut renderer = crate::app::tests::headless_renderer();
    let size = Size::new(1396.0, 873.0);
    // Moves the real pointer to `to` over the mounted picker and applies
    // what it reports, as the application would.
    let mut point = |app: &mut Cagents, cache: Cache, to: Point| {
        let mut ui = UserInterface::build(app.resume_dialog().unwrap(), size, cache, &mut renderer);
        let mut messages = Vec::new();
        let _ = ui.update(
            &[Event::Mouse(mouse::Event::CursorMoved { position: to })],
            mouse::Cursor::Available(to),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        let cache = ui.into_cache();
        for message in messages {
            if let Message::ResumeConversation(action) = message {
                drop(app.update(Message::ResumeConversation(action)));
            }
        }
        cache
    };
    let row = |app: &Cagents, title: &str| {
        let ui = UserInterface::build(
            app.resume_dialog().unwrap(),
            size,
            Cache::new(),
            &mut crate::app::tests::headless_renderer(),
        );
        let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
        let name = format!("Resume {title}");
        let rect = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .find(|node| node.node().label() == Some(name.as_str()))
            .unwrap_or_else(|| panic!("mounted {name}"))
            .node()
            .bounds()
            .unwrap();
        Point::new(
            ((rect.x0 + rect.x1) / 2.0) as f32,
            ((rect.y0 + rect.y1) / 2.0) as f32,
        )
    };
    let selected = |app: &Cagents| app.resume_ui.selected_row().unwrap().title.clone();
    // The pointer crossing rows reaches only the picker, so no update
    // it makes rebuilds the workspace's projection.
    let projections = crate::app::terminal_output_tests::projections();
    let mut cache = Cache::new();
    let second = row(&app, "Row 2");
    // Opened beneath a pointer that rests on a row, the picker keeps its own.
    cache = point(&mut app, cache, second);
    assert_eq!(selected(&app), "Row 0");
    cache = point(&mut app, cache, second + iced::Vector::new(1.0, 0.0));
    assert_eq!(selected(&app), "Row 2");
    // Leaving by any side, including below the dialog where the list
    // hears nothing, leaves the selection where it was.
    for outside in [
        Point::new(1300.0, 860.0),
        Point::new(1300.0, 500.0),
        Point::new(600.0, 30.0),
    ] {
        cache = point(&mut app, cache, outside);
        assert_eq!(selected(&app), "Row 2", "{outside:?}");
    }
    let fourth = row(&app, "Row 4");
    cache = point(&mut app, cache, fourth);
    assert_eq!(selected(&app), "Row 4");
    drop(cache);
    // A row reported after the matches changed under it selects nothing.
    let stale = app.resume_ui.rows[app.resume_ui.visible[7]].card;
    drop(app.update(Message::ResumeConversation(Action::Point(3, stale))));
    assert_eq!(selected(&app), "Row 4");
    assert_eq!(
        crate::app::terminal_output_tests::projections(),
        projections
    );
}

/// Lists what `app` keeps, as opening the picker does, up to the providers'
/// own histories.
fn list_kept(app: &mut Cagents) {
    list_kept_within(app, None);
}

fn list_kept_within(app: &mut Cagents, scope: Option<Scope>) {
    app.resume_ui.open = true;
    let task = app.list_conversations(scope);
    let generation = app.resume_ui.generation;
    let mut actions = cosmic::iced::runtime::task::into_stream(task).unwrap();
    loop {
        let action = cosmic::iced::futures::executor::block_on(actions.next())
            .expect("the listing says how much there is to read");
        let cosmic::iced::runtime::Action::Output(cosmic::Action::App(
            Message::ResumeConversation(Action::Indexed(_, progress)),
        )) = action
        else {
            continue;
        };
        let progress = match progress {
            Progress::Counted(_) => break,
            // Without seeds no agent is asked for its conversations.
            Progress::Saved { entries, error, .. } => Progress::Saved {
                entries,
                seeds: Arc::from([]),
                homes: Vec::new(),
                error,
            },
            progress => progress,
        };
        drop(app.update_resume(Action::Indexed(generation, progress)));
    }
    drop(app.update_resume(Action::Indexed(generation, Progress::Finished)));
}

/// A closed chat of `app` with `text` kept for it.
fn closed_with(app: &mut Cagents, entry: &SavedConversation, text: &str) {
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(CardState {
        id: entry.card,
        generation: durable.generation,
        title: entry.title.clone(),
        width_fraction: 0.5,
        existence: project_ui::removed_existence("closed by user"),
        kind: CardKind::Chat(entry.session.clone()),
    });
    if !text.is_empty() {
        durable.kept_chat_drafts.insert(
            entry.card,
            crate::model::KeptChatDraft {
                text: text.into(),
                closed_at_unix_ms: unix_millis(),
                ..Default::default()
            },
        );
    }
}

fn never_started(directory: &Path) -> SavedConversation {
    let mut entry = saved(directory);
    entry.session.launch.session_id = None;
    entry.session.proof = None;
    entry.title = "New chat".into();
    assert!(entry.session.is_unstarted());
    entry
}

fn row_label(app: &Cagents, card: CardId) -> Option<&'static str> {
    let row = app.resume_ui.rows.iter().find(|row| row.card == card)?;
    app.row_state(row).map(|(label, _)| label)
}

#[test]
fn a_closed_chat_says_it_has_an_unsent_message_and_is_found_by_its_words() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = saved(directory.path());
    closed_with(&mut app, &entry, "Ask about the zeppelin invoice");
    // The same conversation, closed again later with nothing unsent.
    let again = SavedConversation {
        card: CardId::new(),
        ..entry.clone()
    };
    closed_with(&mut app, &again, "");

    list_kept(&mut app);
    assert_eq!(app.resume_ui.rows.len(), 1, "one conversation is one row");
    assert_eq!(row_label(&app, entry.card), Some("Unsent message"));
    assert_eq!(app.resume_ui.rows[0].title, entry.title);
    let _ = app.update_resume(Action::Query("ZEPPELIN".into()));
    assert_eq!(app.resume_ui.visible.len(), 1);

    drop(app.update_resume(Action::Resume(entry.card)));
    let card = app.workspace.focused().unwrap();
    assert_eq!(
        app.chat_composer_text(card).as_deref().map(str::trim),
        Some("Ask about the zeppelin invoice")
    );
    assert!(app.kept_chat_entry(entry.card).is_none());
}

/// The Unsent reach lists what was never sent wherever its chat ran, and is
/// offered only while there is some.
#[test]
fn unsent_messages_of_every_project_are_one_press_away() {
    let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let sent = SavedConversation {
        session: {
            let mut session = saved(here.path()).session;
            session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            session
        },
        ..saved(here.path())
    };
    let unsent = saved(there.path());
    let looked = |app: &mut Cagents| {
        let scope = Scope {
            reach: Reach::Project,
            project: "shop".into(),
            roots: vec![here.path().into()],
            worktree: None,
            ..Scope::default()
        };
        app.resume_ui.open = true;
        app.resume_ui.scope = Some(scope);
        let generation = app.resume_ui.generation;
        app.resume_ui.rows.clear();
        list(app, generation, vec![sent.clone(), unsent.clone()]);
    };
    let back = |app: &mut Cagents| {
        assert!(app.step_resume_reach(true).units() > 0);
        app.resume_ui.scope.as_ref().unwrap().reach
    };
    looked(&mut app);
    assert_eq!(app.resume_ui.counts, [0, 1, 2, 0]);
    assert_eq!(back(&mut app), Reach::Everywhere, "nothing is unsent");

    closed_with(&mut app, &unsent, "Ask about the invoice");
    looked(&mut app);
    assert_eq!(app.resume_ui.counts, [0, 1, 2, 1]);
    assert_eq!(app.resume_ui.row_at(0).unwrap().card, sent.card);
    assert_eq!(back(&mut app), Reach::Unsent);
    assert_eq!(app.resume_ui.visible.len(), 1);
    assert_eq!(app.resume_ui.row_at(0).unwrap().card, unsent.card);
    // A search that finds none of them keeps it, to say so.
    let _ = app.update_resume(Action::Query("zzzz".into()));
    hears(&mut app, Vec::new(), false);
    assert_eq!(app.resume_empty_reason(), "No chats match “zzzz”.");
    assert!(app.resume_ui.holds_unsent());
}

/// In its last week the preview says until when an unsent message is kept.
#[test]
fn an_unsent_message_says_when_it_goes_in_its_last_week() {
    const DAY: i64 = 24 * 60 * 60 * 1000;
    let now = unix_millis();
    let kept = |days_ago: i64| crate::model::KeptChatDraft {
        text: "Ask about the invoice".into(),
        closed_at_unix_ms: now - days_ago * DAY,
        ..Default::default()
    };
    let ends = |drafts: &[&crate::model::KeptChatDraft]| {
        let unsent = unsent::Unsent::of(drafts, false, Vec::new()).unwrap();
        unsent.ends(now)
    };
    let (new, old) = (kept(1), kept(27));
    assert_eq!(ends(&[&new]), None);
    assert!(ends(&[&old]).is_some());
    assert_eq!(ends(&[&new, &old]), ends(&[&old]), "the first to go");
}

/// Delete, with nothing typed, throws an unsent message away: a chat never
/// started leaves the list, any other loses its mark. Undo brings back each in
/// turn, and only leaving the list lets go of them.
#[test]
fn an_unsent_message_is_thrown_away_and_taken_back() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let started = saved(directory.path());
    let draft = never_started(directory.path());
    let queued = SavedConversation {
        card: CardId::new(),
        ..never_started(directory.path())
    };
    closed_with(&mut app, &started, "Ask about the zeppelin invoice");
    closed_with(&mut app, &draft, "Sketch the harbour map");
    closed_with(&mut app, &queued, "And the pier");
    let drafts = &mut Arc::make_mut(&mut app.durable).kept_chat_drafts;
    drafts
        .get_mut(&queued.card)
        .unwrap()
        .waiting
        .push(chat::QueuedMessage {
            id: "waiting".into(),
            text: "Then the lighthouse".into(),
            editable: true,
            delivery: Default::default(),
            attachments: Vec::new(),
        });
    list_kept(&mut app);
    let choose = |app: &mut Cagents, card: CardId| {
        let state = &app.resume_ui;
        let at = state
            .visible
            .iter()
            .position(|&index| state.rows[index].card == card)
            .expect("listed");
        drop(app.update_resume(Action::Point(at, card)));
    };
    let delete = crate::app::tests::KeyPress::named(keyboard::key::Named::Delete).event();
    let undo = crate::app::tests::KeyPress::character("z")
        .modifiers(keyboard::Modifiers::COMMAND)
        .event();
    assert!(app.resume_key_event(&undo).is_none(), "nothing to undo");

    choose(&mut app, queued.card);
    assert!(app.resume_key_event(&delete).is_none(), "it waits to go");

    // An empty field tells of the key too, which leaves the chosen row chosen.
    choose(&mut app, draft.card);
    drop(app.update_resume(Action::Query(String::new())));
    assert!(app.resume_key_event(&delete).is_some());
    assert_eq!(app.resume_ui.visible.len(), 2);
    choose(&mut app, started.card);
    assert!(app.resume_key_event(&delete).is_some());
    assert_eq!(row_label(&app, started.card), None);
    assert_eq!(app.resume_ui.selected_row().unwrap().card, started.card);
    assert!(app.resume_key_event(&delete).is_none(), "nothing is left");
    assert_eq!(app.durable.kept_chat_drafts.len(), 3, "until it closes");

    assert!(app.resume_key_event(&undo).is_some());
    assert_eq!(row_label(&app, started.card), Some("Unsent message"));
    assert!(app.resume_key_event(&undo).is_some());
    assert_eq!(app.resume_ui.selected_row().unwrap().card, draft.card);
    drop(app.update_resume(Action::Query("zeppelin".into())));
    assert_eq!(app.resume_ui.visible.len(), 1, "found by its words again");
    assert!(app.resume_key_event(&delete).is_none(), "a letter's");
    // The field empties before the key is told of here.
    // The keys that led there come first.
    drop(app.update_resume(Action::Query(String::new())));
    let all = crate::app::tests::KeyPress::character("a")
        .modifiers(keyboard::Modifiers::COMMAND)
        .event();
    assert!(app.resume_key_event(&all).is_none());
    assert!(app.resume_key_event(&delete).is_none(), "the last letter's");
    choose(&mut app, started.card);
    app.resume_ui.loading = true;
    assert!(app.resume_key_event(&delete).is_none(), "a chat is opening");
    app.resume_ui.loading = false;
    assert!(app.resume_key_event(&delete).is_some());
    assert!(app.resume_key_event(&undo).is_some());
    drop(app.update_resume(Action::Query("zeppelin".into())));

    drop(app.update_resume(Action::Discard(draft.card)));
    drop(app.update_resume(Action::Discard(started.card)));
    assert!(app.resume_ui.visible.is_empty());
    // What was written since isn't what was thrown away.
    let drafts = &mut Arc::make_mut(&mut app.durable).kept_chat_drafts;
    drafts.get_mut(&started.card).unwrap().text = "Ask again".into();
    drop(app.update_resume(Action::Close));
    let kept = &app.durable.kept_chat_drafts;
    assert!(!kept.contains_key(&draft.card));
    assert_eq!(kept[&started.card].text, "Ask again");
    assert!(kept.contains_key(&queued.card));
}

/// A chat found by what it had not sent stays where it was left: its words
/// are in the composer, and those a sent message shares aren't what was
/// looked for.
#[test]
fn a_chat_found_by_its_unsent_words_opens_at_no_message() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = saved(directory.path());
    closed_with(&mut app, &entry, "Ask about the zeppelin invoice");
    list_kept(&mut app);
    for (query, opens_at) in [
        ("about the zeppelin", None),
        ("the parser path invoice", Some("the parser path")),
    ] {
        let _ = app.update_resume(Action::Query(query.into()));
        let mut told = said_in(&app, &entry.title, 0, "The parser takes another path");
        told.whole = false;
        told.together = false;
        hears(&mut app, vec![told], false);
        let search = Search::of(&app.resume_ui).unwrap();
        let words = search.words_said(&app.resume_ui.rows[0]);
        assert_eq!(words.as_deref(), opens_at, "{query}");
    }
}

#[test]
fn chats_never_started_are_rows_that_open_with_their_text_unsent() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let first = never_started(directory.path());
    let second = never_started(directory.path());
    closed_with(&mut app, &first, "\n  Plan the garden\nthen the shed");
    closed_with(&mut app, &second, "Compare the two quotes");
    // Nothing was kept for this one, so there is nothing to list.
    closed_with(&mut app, &never_started(directory.path()), "");

    list_kept(&mut app);
    let mut titles: Vec<_> = app
        .resume_ui
        .rows
        .iter()
        .map(|row| row.title.as_str())
        .collect();
    titles.sort_unstable();
    assert_eq!(titles, ["Compare the two quotes", "Plan the garden"]);
    assert_eq!(row_label(&app, first.card), Some("Unsent message"));

    drop(app.update_resume(Action::Resume(first.card)));
    let card = app.workspace.focused().unwrap();
    assert_eq!(
        app.chat_composer_text(card).unwrap().trim(),
        "Plan the garden\nthen the shed"
    );
    assert!(!app.chat_start_began(card), "nothing is sent or started");
    assert!(app.kept_chat_entry(first.card).is_none());
    assert!(app.kept_chat_entry(second.card).is_some());

    // The other one still opens as itself beside the one just reopened.
    list_kept(&mut app);
    assert_eq!(row_label(&app, first.card), None);
    drop(app.update_resume(Action::Resume(second.card)));
    let other = app.workspace.focused().unwrap();
    assert_ne!(other, card);
    assert_eq!(
        app.chat_composer_text(other).unwrap().trim(),
        "Compare the two quotes"
    );
}

/// A chat saved here takes its place and its warning from its transcript,
/// which a terminal may have written since.
#[test]
fn a_saved_chat_is_as_recent_as_its_transcript() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    let generation = app.resume_ui.generation;
    let now = unix_millis();
    let chat = |saved_at| {
        let mut entry = saved(directory.path());
        entry.session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        entry.updated_at_unix_ms = saved_at;
        entry
    };
    // Continued in a terminal since it was saved, and closed here just now.
    let (continued, closed) = (chat(1), chat(now));
    list(
        &mut app,
        generation,
        vec![continued.clone(), closed.clone()],
    );
    let row = |app: &Cagents, entry: &SavedConversation| {
        let rows = &app.resume_ui.rows;
        rows.iter().position(|row| row.card == entry.card).unwrap()
    };
    let notice = |app: &Cagents, entry: &SavedConversation| {
        let row = &app.resume_ui.rows[row(app, entry)];
        app.resume_notice(row, now).map(|(text, _)| text)
    };
    assert_eq!(row(&app, &closed), 0);
    // Saving it says nothing of whether it runs.
    assert_eq!(notice(&app, &closed), None);

    let wrote = |app: &mut Cagents, entry: &SavedConversation, at| {
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::Found {
                conversations: Vec::new(),
                keys: Vec::new(),
                titles: Vec::new(),
                matched: vec![(entry.card, found(directory.path(), "Found", at))],
                read: 1,
            },
        ));
    };
    let running = "Active moments ago. It may still be running in another window or terminal.";
    wrote(&mut app, &closed, now - 1_000);
    wrote(&mut app, &continued, now + 1_000);
    assert_eq!(row(&app, &continued), 0, "it was active last");
    assert_eq!(notice(&app, &continued).as_deref(), Some(running));
    assert_eq!(notice(&app, &closed).as_deref(), Some(running));

    // Once this window knows that its own chat stopped, what that chat wrote
    // is no sign of another. What is written afterwards is.
    app.note_conversation_stopped(&closed.session);
    assert_eq!(notice(&app, &closed), None);
    assert_eq!(notice(&app, &continued).as_deref(), Some(running));
    wrote(&mut app, &closed, now + 60_000);
    assert_eq!(notice(&app, &closed).as_deref(), Some(running));
}

#[test]
fn unsent_text_opens_in_the_open_project_once_its_folder_is_gone() {
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("gone");
    let here = root.path().join("here");
    std::fs::create_dir(&here).unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let entry = saved(&gone);
    closed_with(&mut app, &entry, "Text from the removed folder");

    app.active_workspace = None;
    list_kept(&mut app);
    assert!(app.resume_ui.missing.contains(&gone));
    let row = &app.resume_ui.rows[0];
    assert_eq!(
        resume_warning(row, unix_millis(), true, false).as_deref(),
        Some("Its folder no longer exists, so its unsent message opens in a new chat.")
    );
    drop(app.update_resume(Action::Resume(entry.card)));
    assert!(app.resume_ui.open && app.resume_ui.error.is_some());
    assert!(app.kept_chat_entry(entry.card).is_some(), "still kept");

    app.active_workspace = Some(here.clone());
    drop(app.update_resume(Action::Resume(entry.card)));
    let card = app.workspace.focused().unwrap();
    assert_eq!(
        app.chat_composer_text(card).unwrap().trim(),
        "Text from the removed folder"
    );
    assert_eq!(
        saved_chat(&app, card)
            .unwrap()
            .launch
            .recipe
            .working_directory,
        here
    );
    assert!(!app.chat_start_began(card));
}

#[test]
fn unsent_text_stays_kept_while_the_agent_of_a_gone_folder_would_not_stop() {
    use super::super::chat_ui::tests::{live_chat_in, write};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let [runtime, checkout, here] = ["runtime", "checkout", "here"].map(|name| root.join(name));
    for path in [&runtime, &checkout, &here] {
        std::fs::create_dir(path).unwrap();
    }
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.worktree_protections.use_fixture_runtime(runtime);
    let card = live_chat_in(
        &mut app,
        Provider::Claude,
        &checkout,
        Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
    );
    write(&mut app, card, "Only once");
    drop(app.update(Message::CloseCard(card)));
    let stop = app.background_close_for_test(card).unwrap();
    drop(app.update(Message::ChatUi(chat_ui::Action::Retired(
        stop,
        Err("Stop was refused".into()),
    ))));
    std::fs::remove_dir(&checkout).unwrap();
    app.active_workspace = Some(here);

    list_kept(&mut app);
    assert_eq!(row_label(&app, card), Some("Unsent message"));
    let shown = picker_texts(&mut app, 1100.0).join("\n");
    assert!(
        shown.contains("opens read-only. Its unsent message stays kept."),
        "{shown}"
    );
    assert!(!shown.contains("opens in a new chat"), "{shown}");

    drop(app.update_resume(Action::Resume(card)));
    let reader = app.workspace.focused().unwrap();
    assert_ne!(reader, card);
    assert!(
        app.durable.local_only_cards.contains(&reader),
        "it opened to read"
    );
    assert_eq!(app.held_chat_draft(reader), None);
    assert_eq!(app.durable.kept_chat_drafts[&card].text, "Only once");
}

/// What the picker says on screen in a window `width` wide.
fn picker_texts(app: &mut Cagents, width: f32) -> Vec<String> {
    (app.window_geometry.width, app.window_geometry.height) = (width, 900.0);
    super::super::chat_ui::tests::texts(
        app.resume_dialog().expect("the picker is open"),
        iced::Size::new(width, 900.0),
    )
}

fn count_of(shown: &[String], said: &str) -> usize {
    shown.iter().filter(|text| text.contains(said)).count()
}

/// The row says that a message was not sent, and the preview, or the lines
/// under a narrow list, shows the message without saying either again.
#[test]
fn an_unsent_message_is_said_once_beside_its_row() {
    let directory = tempfile::tempdir().unwrap();
    for (entry, wide, narrow, new_chat) in [
        // Listed by how its message begins, with all of it in the preview.
        (never_started(directory.path()), 2, 1, 1),
        (saved(directory.path()), 1, 1, 0),
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        closed_with(&mut app, &entry, "Plan the garden\nthen the shed");
        list_kept(&mut app);
        let shown = picker_texts(&mut app, 1100.0);
        assert_eq!(count_of(&shown, "Unsent message"), 1, "{shown:?}");
        assert_eq!(count_of(&shown, "Plan the garden"), wide, "{shown:?}");
        assert_eq!(count_of(&shown, "then the shed"), 1, "{shown:?}");
        assert_eq!(count_of(&shown, "New chat"), new_chat, "{shown:?}");
        let shown = picker_texts(&mut app, 600.0);
        assert_eq!(count_of(&shown, "Unsent message"), 1, "{shown:?}");
        assert_eq!(count_of(&shown, "Plan the garden"), narrow, "{shown:?}");
    }
}

#[test]
fn unsent_text_past_its_time_is_not_offered() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let old = never_started(directory.path());
    closed_with(&mut app, &old, "Too old");
    Arc::make_mut(&mut app.durable)
        .kept_chat_drafts
        .get_mut(&old.card)
        .unwrap()
        .closed_at_unix_ms = unix_millis() - crate::model::KeptChatDraft::RETENTION_MS - 1;

    list_kept(&mut app);
    assert!(app.resume_ui.rows.is_empty());
}

/// What was written in a pane closed here is found on the row of the pane
/// that has the chat now, even where `/resume` was typed in that one, and
/// going there brings it back.
#[test]
fn unsent_text_of_a_chat_open_again_is_found_on_its_row() {
    use super::super::chat_ui::tests::live_chat_in;

    let directory = tempfile::tempdir().unwrap();
    for asked_there in [false, true] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let id = Some("f0e49307-af96-4edd-b23f-60b185fe4fea");
        let open = live_chat_in(&mut app, Provider::Claude, directory.path(), id);
        let mut entry = SavedConversation {
            session: saved_chat(&app, open).unwrap(),
            ..saved(directory.path())
        };
        let here = SavedConversation {
            card: open,
            open: true,
            ..entry.clone()
        };
        entry.session.id = TerminalId::new();
        closed_with(&mut app, &entry, "Ask about the zeppelin invoice");

        if asked_there {
            app.resume_ui.open = true;
            app.resume_ui.asked_from = Some(open);
            let generation = app.resume_ui.generation;
            list(&mut app, generation, vec![here]);
        } else {
            list_kept(&mut app);
        }
        assert_eq!(app.resume_ui.rows.len(), 1);
        assert_eq!(row_label(&app, open), Some("Unsent message"));
        let _ = app.update_resume(Action::Query("zeppelin".into()));
        assert_eq!(app.resume_ui.visible.len(), 1);

        let panes = app.workspace.order().count();
        drop(app.update_resume(Action::Resume(open)));
        assert_eq!(app.workspace.order().count(), panes);
        assert_eq!(
            app.chat_composer_text(open).unwrap().trim(),
            "Ask about the zeppelin invoice"
        );
        assert!(app.kept_chat_entry(entry.card).is_none());
    }
}

/// The notice that kept them sends the reader here, so a chat nobody started
/// is listed for a file alone, and so is a conversation that has one.
#[test]
fn a_file_a_device_never_received_is_found_with_its_closed_chat() {
    let directory = tempfile::tempdir().unwrap();
    for started in [false, true] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = if started {
            saved(directory.path())
        } else {
            never_started(directory.path())
        };
        closed_with(&mut app, &entry, "");
        app.keep_undelivered_file(entry.card);

        list_kept(&mut app);
        assert_eq!(app.resume_ui.rows.len(), 1, "started: {started}");
        assert_eq!(row_label(&app, entry.card), Some("Unsent message"));
        let work = app.resume_ui.rows[0].unsent.as_ref().unwrap();
        assert_eq!(work.files, ["first.txt"]);
        assert_eq!(work.beginning().as_deref(), Some("first.txt"));
        let _ = app.update_resume(Action::Query("first.txt".into()));
        assert_eq!(app.resume_ui.visible.len(), 1);
    }
}

/// What was thrown away is not brought back by opening the chat: neither
/// into a new chat, where the folder is gone, nor onto the clipboard, where
/// another window has the chat.
#[test]
fn an_unsent_message_thrown_away_is_not_used_by_opening_its_chat() {
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("gone");
    let here = root.path().join("here");
    std::fs::create_dir(&here).unwrap();
    // Claude's opens as history without its folder; another agent's can't.
    for provider in [Provider::Claude, Provider::Codex] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut closed = saved(&gone);
        let account = crate::account::Account::system(provider);
        let mut session =
            chat::fresh_session(provider, TerminalId::new(), gone.clone(), &account).unwrap();
        session.launch.session_id = closed.session.launch.session_id.take();
        session.proof = closed.session.proof.take();
        closed.session = session;
        closed_with(&mut app, &closed, "Text from the removed folder");
        app.active_workspace = Some(here.clone());
        list_kept(&mut app);
        assert!(app.offers_unsent_work(&closed));
        drop(app.update_resume(Action::Discard(closed.card)));
        assert!(!app.offers_unsent_work(&closed));
        drop(app.update_resume(Action::UndoDiscard));
        assert!(app.offers_unsent_work(&closed));
        drop(app.update_resume(Action::Discard(closed.card)));
        drop(app.update_resume(Action::Resume(closed.card)));
        assert!(
            app.workspace.order().all(|card| {
                app.chat_composer_text(card)
                    .is_none_or(|text| !text.contains("removed folder"))
            }),
            "{provider:?}"
        );
    }

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let earlier = saved(&here);
    closed_with(&mut app, &earlier, "Then the shed");
    let there = SavedConversation {
        card: CardId::new(),
        open: true,
        ..earlier.clone()
    };
    app.resume_ui.open = true;
    let generation = app.resume_ui.generation;
    list(&mut app, generation, vec![there.clone()]);
    assert_eq!(row_label(&app, there.card), Some("Unsent message"));
    drop(app.update_resume(Action::Discard(there.card)));
    assert!(app.copy_unsent_words(&there).is_none());
    drop(app.update_resume(Action::Close));
    assert!(app.durable.kept_chat_drafts.is_empty());
}

/// This window can't go to a chat another one has open, but it has the words
/// written for it here: choosing the chat copies them, and they stay kept.
#[test]
fn unsent_text_of_a_chat_open_in_another_window_is_found_and_copied() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let earlier = saved(directory.path());
    closed_with(&mut app, &earlier, "Ask about the zeppelin\nand its price");
    let later = SavedConversation {
        card: CardId::new(),
        ..earlier.clone()
    };
    closed_with(&mut app, &later, "Then the shed");
    Arc::make_mut(&mut app.durable)
        .kept_chat_drafts
        .get_mut(&earlier.card)
        .unwrap()
        .closed_at_unix_ms -= 60_000;
    let before = app.durable.kept_chat_drafts.clone();
    let there = SavedConversation {
        card: CardId::new(),
        open: true,
        ..earlier.clone()
    };
    app.resume_ui.open = true;
    let generation = app.resume_ui.generation;
    list(&mut app, generation, vec![there.clone()]);
    assert_eq!(row_label(&app, there.card), Some("Unsent message"));
    let shown = picker_texts(&mut app, 1100.0);
    assert_eq!(count_of(&shown, "Choose it to copy this message."), 1);
    let _ = app.update_resume(Action::Query("zeppelin".into()));
    assert_eq!(app.resume_ui.visible.len(), 1);

    let panes = app.workspace.order().count();
    let task = app.update_resume(Action::Resume(there.card));
    let mut actions = cosmic::iced::runtime::task::into_stream(task).unwrap();
    let action = cosmic::iced::futures::executor::block_on(actions.next());
    let Some(iced::runtime::Action::Clipboard(iced::runtime::clipboard::Action::Write {
        contents,
        ..
    })) = action
    else {
        panic!("the words are copied");
    };
    assert_eq!(
        contents,
        "Ask about the zeppelin\nand its price\nThen the shed"
    );
    // The words stay, but may since have been sent in the other window.
    let mut copied = before;
    for draft in copied.values_mut() {
        draft.sending = true;
        draft.sent_after = crate::model::SentAfter::Unseen;
    }
    assert_eq!(app.durable.kept_chat_drafts, copied);
    assert_eq!(app.workspace.order().count(), panes);
    assert!(!app.resume_ui.open);
    let said = &app.status.as_ref().unwrap().message;
    assert!(said.contains("its unsent message was copied"), "{said}");
    assert!(said.ends_with("It stays kept here too."), "{said}");

    app.resume_ui.open = true;
    let generation = app.resume_ui.generation;
    list(&mut app, generation, vec![there.clone()]);
    assert_eq!(row_label(&app, there.card), Some("May not have been sent"));
}

#[test]
fn unsent_work_counts_the_queue_and_files_and_says_when_it_may_have_gone() {
    let mut draft = crate::model::KeptChatDraft {
        waiting: vec![chat::QueuedMessage::new(
            "one".into(),
            "Then the tests".into(),
        )],
        attachments: vec![chat::Attachment::file("/work/plan.txt")],
        ..Default::default()
    };
    let work = unsent::Unsent::of(&[&draft], false, Vec::new()).unwrap();
    assert_eq!(work.messages, ["Then the tests"]);
    assert_eq!(work.files, ["plan.txt"]);
    assert_eq!(
        work.label(),
        "May not have been sent",
        "nobody saw what became of the queue"
    );
    let returned = unsent::Unsent::of(&[&draft], true, Vec::new()).unwrap();
    assert!(returned.messages.is_empty(), "its queue already went back");
    assert_eq!(returned.beginning().as_deref(), Some("plan.txt"));
    assert_eq!(returned.label(), "Unsent message");
    draft.text = "Go".into();
    draft.sending = true;
    let work = unsent::Unsent::of(&[&draft], true, Vec::new()).unwrap();
    assert_eq!(work.messages, ["Go"]);
    assert_eq!(work.label(), "May not have been sent");
    draft.text = "long ".repeat(1_000_000);
    let work = unsent::Unsent::of(&[&draft], true, Vec::new()).unwrap();
    let kept: usize = work
        .messages
        .iter()
        .chain(&work.words)
        .map(String::len)
        .sum();
    assert!(kept < 4_000, "the preview and search hold {kept} bytes");
    assert!(unsent::Unsent::of(&[&Default::default()], false, Vec::new()).is_none());
}

/// What another agent sent a chat is kept with it, but is no unsent work of the
/// person's: no row offers it, unless words of theirs were kept beside it.
#[test]
fn a_queue_of_only_anothers_messages_is_no_unsent_work() {
    let directory = tempfile::tempdir().unwrap();
    let sent = super::super::chat_ui::tests::prompt_of_its_owner("sent");
    for confirmed in [true, false] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        closed_with(&mut app, &entry, "words");
        let draft = Arc::make_mut(&mut app.durable)
            .kept_chat_drafts
            .get_mut(&entry.card)
            .unwrap();
        draft.text.clear();
        draft.waiting = vec![sent.clone()];
        draft.confirmed_waiting = confirmed.then(|| {
            Box::new(ConfirmedQueueSource {
                source: entry.session.clone(),
                account_scope: None,
                confirmed_session: entry.session.launch.session_id.clone(),
                fingerprint: Some(chat::exited_queue_fingerprint(["sent"])),
                direct_queue_ids: None,
            })
        });
        assert!(!draft.holds_unsent_work() && !draft.is_empty());
        assert!(app.kept_chat_entry(entry.card).is_none());
        assert!(app.recoverable_queued_draft(&entry).is_none());
        assert!(!app.offers_unsent_work(&entry));
        list_kept(&mut app);
        // Its conversation is listed as any other is.
        let rows = &app.resume_ui.rows;
        let listed: Vec<_> = rows.iter().map(|row| (row.card, &row.title)).collect();
        assert_eq!(listed, [(entry.card, &entry.title)]);
        assert!(rows[0].unsent.is_none(), "confirmed: {confirmed}");
        assert_eq!(row_label(&app, entry.card), None);

        let drafts = &mut Arc::make_mut(&mut app.durable).kept_chat_drafts;
        drafts.get_mut(&entry.card).unwrap().text = "And the pier".into();
        assert!(app.recoverable_queued_draft(&entry).is_none());
        list_kept(&mut app);
        assert_eq!(app.resume_ui.rows.len(), 1);
        let unsent = app.resume_ui.rows[0].unsent.as_ref().unwrap();
        assert_eq!(unsent.messages, ["And the pier"]);
        assert_eq!(unsent.label(), "Unsent message");
        assert_eq!(app.durable.kept_chat_drafts[&entry.card].waiting.len(), 1);
    }
}

/// A message saved only by its beginning is listed even where it opens as
/// another agent's, as the person may have pasted that, but not as theirs.
#[test]
fn unsent_work_lists_a_cut_message_without_saying_whose_it_is() {
    let sent = super::super::chat_ui::tests::prompt_of_its_owner("sent").text;
    let long = "x".repeat(chat::QueuedMessage::PREVIEW_BYTES);
    let draft = crate::model::KeptChatDraft {
        waiting: vec![chat::QueuedMessage::new(
            "cut".into(),
            format!("{sent}\n{long}\nWhat is this?"),
        )],
        ..Default::default()
    };
    let work = unsent::Unsent::of(&[&draft], false, Vec::new()).unwrap();
    assert!(work.cut);
    assert!(work.messages[0].starts_with(&sent));
}

#[test]
fn preview_heading_abbreviates_home_directory_paths() {
    let app = crate::app::tests::context_inspector_test_app(false);
    let heading_texts = |directory: &Path| {
        let row = Row::saved(saved(directory), "Fixture".into(), "fixture".into());
        crate::app::chat_ui::tests::texts(
            app.resume_preview_heading(&row, 1),
            iced::Size::new(600.0, 200.0),
        )
    };

    let outside = Path::new("/etc/fixture-project");
    let shown = heading_texts(outside);
    assert!(
        shown.iter().any(|text| text == "/etc/fixture-project"),
        "a path outside home stays in full: {shown:?}"
    );

    if let Some(home) = crate::ui_controls::home_folder() {
        let inside = home.join("work/fixture-project");
        let raw = inside.display().to_string();
        let shown = heading_texts(&inside);
        assert!(
            shown.iter().any(|text| text == "~/work/fixture-project"),
            "a path under home uses ~/: {shown:?}"
        );
        assert!(
            !shown.iter().any(|text| text.contains(raw.as_str())),
            "the raw home prefix is not drawn: {shown:?}"
        );
    }
}

#[test]
fn cached_scope_places_reuse_table_and_invalidate_on_resolve() {
    let mut scope = Scope {
        reach: Reach::Project,
        project: "shop".into(),
        roots: vec![PathBuf::from("/link/shop")],
        worktree: None,
        ..Scope::default()
    };
    let rows = vec![
        Row::found(
            found(Path::new("/link/shop/src"), "Via link", 2),
            Provider::Claude,
            "Work".into(),
            "shop".into(),
        ),
        Row::found(
            found(Path::new("/real/shop/src"), "Via real", 1),
            Provider::Claude,
            "Work".into(),
            "shop".into(),
        ),
    ];
    let mut cache = (0, HashMap::new());
    let first_id = scope.places_table().id;
    let (visible, _, counts) = resume_matches_cached(
        &rows,
        0,
        "",
        None,
        &heard::Listening::default(),
        Some(&scope),
        &mut cache,
        &mut None,
        None,
    );
    assert_eq!(visible, [0]);
    assert_eq!(counts, [0, 1, 2, 0]);
    assert_eq!(scope.places_table().id, first_id);
    // Resolving with nothing new keeps the cached table.
    assert!(!scope.resolve(vec![
        (PathBuf::from("/other"), PathBuf::from("/elsewhere"),)
    ]));
    assert_eq!(scope.places_table().id, first_id);
    // Adding a resolved target invalidates both the table and per-row cache.
    assert!(scope.resolve(vec![(
        PathBuf::from("/link/shop"),
        PathBuf::from("/real/shop"),
    )]));
    assert_ne!(scope.places_table().id, first_id);
    let (visible, _, counts) = resume_matches_cached(
        &rows,
        0,
        "",
        None,
        &heard::Listening::default(),
        Some(&scope),
        &mut cache,
        &mut None,
        None,
    );
    assert_eq!(visible, [0, 1]);
    assert_eq!(counts, [0, 2, 2, 0]);
}

#[test]
fn prebuilt_found_keys_and_heard_passages_match_after_follow_up_keystrokes() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.resume_ui.open = true;
    let entry = saved(directory.path());
    let generation = app.resume_ui.generation;
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(Vec::new(), vec![entry.session.clone()]),
    ));
    app.resume_ui.seed_accounts = vec!["Work Account".into()];
    let mut item = found(directory.path(), "Ledger Audit", 5);
    Arc::make_mut(&mut item.summary).asked = "Check\tthe  INVOICE\nrounding".into();
    let prebuilt = Keys::without_place(
        &item.title,
        Provider::Claude,
        "",
        item.directory(),
        Some(&item.summary),
    );
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::Found {
            conversations: vec![item.clone()],
            keys: vec![prebuilt],
            titles: Vec::new(),
            matched: Vec::new(),
            read: 1,
        },
    ));
    // Matches by title, said, and account fact attached on the UI thread.
    for query in ["ledger", "the invoice", "work account"] {
        let _ = app.update_resume(Action::Query(query.into()));
        assert_eq!(app.resume_ui.visible.len(), 1, "query={query:?}");
    }
    // Heard answer is reused across subsequent keystrokes via cached lowercasing.
    let _ = app.update_resume(Action::Query("marmalade".into()));
    let heard = Heard {
        provider: Provider::Claude,
        conversation: item.id().to_owned(),
        words: 0b1,
        whole: true,
        together: true,
        passages: vec![Passage {
            by_reader: false,
            text: "Special MARMALADE Clause".into(),
        }],
    };
    let question = app.resume_ui.listening.question();
    let _ = app.update_resume(Action::Heard(
        question,
        Ok(Messages {
            heard: vec![heard],
            ..Default::default()
        }),
    ));
    assert_eq!(app.resume_ui.visible.len(), 1);
    let _ = app.update_resume(Action::Query("marmalade clause".into()));
    assert_eq!(app.resume_ui.visible.len(), 1);
    let _ = app.update_resume(Action::Query("marmalade absent".into()));
    assert!(app.resume_ui.visible.is_empty());
}

#[test]
fn kept_resume_persists_origin_instead_of_every_worktree_root() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_path_buf();
    let feature = root.join("wt-feature");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.sidebar_model.projects.push(SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "project".into(),
        root.join(".git"),
        vec![
            crate::sidebar::SidebarWorktree::from_durable(
                crate::model::WorktreeId::new(),
                root.clone(),
                Some("main".into()),
            ),
            crate::sidebar::SidebarWorktree::from_durable(
                crate::model::WorktreeId::new(),
                feature,
                Some("feature".into()),
            ),
        ],
        Vec::new(),
    ));
    let scope = app.resume_scope(&root).expect("project scope");
    assert_eq!(scope.origin.as_deref(), Some(root.as_path()));
    drop(app.open_resume(Some(scope)));
    let _ = app.update_resume(Action::Reach(Reach::Worktree));
    let kept = app.kept_resume().expect("kept resume");
    let json = serde_json::to_value(&kept).unwrap();
    assert!(
        json["scope"].is_null(),
        "origin-backed scope should not serialize full roots: {json}"
    );
    assert!(!json["scope_at"].is_null());

    let mut next = crate::app::tests::context_inspector_test_app(false);
    next.sidebar_model = app.sidebar_model.clone();
    drop(next.reopen_resume(kept));
    let restored = next.resume_ui.scope.as_ref().expect("restored scope");
    assert_eq!(restored.reach, Reach::Worktree);
    assert_eq!(restored.origin.as_deref(), Some(root.as_path()));
    assert_eq!(restored.roots, app.resume_ui.scope.as_ref().unwrap().roots);
}

#[test]
fn open_elsewhere_notice_uses_calm_muted_style() {
    let app = crate::app::tests::context_inspector_test_app(false);
    let mut row = Row::saved(
        saved(Path::new("/tmp/fixture")),
        "Fixture".into(),
        "fixture".into(),
    );
    row.elsewhere = true;

    let (text, style) = app
        .resume_notice(&row, 1)
        .expect("elsewhere row reports notice");
    assert_eq!(text, "Open in another window. Continue it there.");
    let theme = cosmic::Theme::dark();
    assert_eq!(
        style(&theme).color,
        crate::design::muted_text(&theme).color,
        "continue-elsewhere notice should match its muted badge instead of warning yellow"
    );
}

#[test]
fn resume_empty_offers_clickable_button_for_chats_in_other_reaches() {
    use crate::app::chat_ui::test_support::{button_bounds, centre, click, laid_out};
    use iced::advanced::{Layout, mouse};

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let worktree = PathBuf::from("/tmp/project-worktree");
    let project = PathBuf::from("/tmp/project");
    app.resume_ui.scope = Some(Scope {
        reach: Reach::Worktree,
        project: "shop".into(),
        roots: vec![project],
        worktree: Some(WorktreeScope {
            label: "feat-a".into(),
            roots: vec![worktree],
            nested: Vec::new(),
        }),
        ..Scope::default()
    });
    app.resume_ui.rows.push(Row::saved(
        saved(Path::new("/tmp/other")),
        "Other chat".into(),
        "other".into(),
    ));
    app.resume_ui.counts = [0; Reach::ALL.len()];
    app.resume_ui.counts[Reach::Everywhere.index()] = 3;

    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(640.0, 320.0));
    let mut empty = app.resume_empty();
    let (mut tree, node) = laid_out(&mut empty, &renderer, viewport.size());
    let accessible =
        empty
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let button = button_bounds(&accessible, "Show 3 chats in other projects")
        .expect("empty state offers a clickable button for another reach");
    let mut messages = vec![];
    click(
        &mut empty,
        &mut tree,
        Layout::new(&node),
        &renderer,
        mouse::Cursor::Available(centre(button)),
        &viewport,
        &mut messages,
    );
    assert!(
        matches!(
            messages.as_slice(),
            [Message::ResumeConversation(Action::Reach(
                Reach::Everywhere
            ))]
        ),
        "clicking the empty-state button switches directly to that reach: {messages:?}"
    );
    drop(empty);

    // Reach::Unsent uses natural phrasing ("Show N unsent chat(s)") rather than "in Unsent".
    let mut unsent_row = Row::saved(
        saved(Path::new("/tmp/unsent")),
        "Unsent chat".into(),
        "unsent".into(),
    );
    let draft = crate::model::KeptChatDraft {
        text: "Draft".into(),
        ..Default::default()
    };
    unsent_row.unsent = unsent::Unsent::of(&[&draft], false, Vec::new()).map(Box::new);
    app.resume_ui.rows.push(unsent_row);
    app.resume_ui.counts = [0; Reach::ALL.len()];
    app.resume_ui.counts[Reach::Unsent.index()] = 1;
    let mut empty = app.resume_empty();
    let (tree, node) = laid_out(&mut empty, &renderer, viewport.size());
    let accessible =
        empty
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    assert!(
        button_bounds(&accessible, "Show 1 unsent chat").is_some(),
        "singular unsent reach phrasing"
    );
    drop(empty);
    app.resume_ui.counts[Reach::Unsent.index()] = 2;
    let mut empty = app.resume_empty();
    let (tree, node) = laid_out(&mut empty, &renderer, viewport.size());
    let accessible =
        empty
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    assert!(
        button_bounds(&accessible, "Show 2 unsent chats").is_some(),
        "plural unsent reach phrasing"
    );
}

#[test]
fn streaming_found_batches_preserve_stable_order_counts_and_selection_without_resorting() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let generation = reopen(&mut app);
    app.resume_ui.scope = Some(Scope {
        reach: Reach::Project,
        project: "proj".into(),
        roots: vec![dir_a.path().to_path_buf()],
        worktree: None,
        origin: Some(dir_a.path().to_path_buf()),
        places: Arc::default(),
    });

    let mut s1 = saved(dir_a.path());
    s1.title = "Saved newer".into();
    s1.updated_at_unix_ms = 5_000;
    let mut s2 = saved(dir_b.path());
    s2.title = "Saved older".into();
    s2.updated_at_unix_ms = 4_000;
    let seed = s1.session.clone();
    let selected_card = s1.card;

    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(vec![s2, s1], vec![seed]),
    ));
    app.resume_ui.selected = Some(0);
    assert_eq!(app.resume_ui.selected_row().unwrap().card, selected_card);

    // Stream newest-first batches (including timestamp ties with existing rows):
    // should take pure-append fast path with zero full sorts.
    let sorts_before = RESUME_FULL_SORTS.with(Cell::get);
    let batch1 = vec![
        found(dir_a.path(), "Batch 1 tie", 4_000),
        found(dir_a.path(), "Batch 1 mid", 3_500),
        found(dir_b.path(), "Batch 1 other", 3_000),
    ];
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::Found {
            conversations: batch1,
            keys: Vec::new(),
            titles: Vec::new(),
            matched: Vec::new(),
            read: 3,
        },
    ));
    let batch2 = vec![
        found(dir_a.path(), "Batch 2 tie", 3_000),
        found(dir_a.path(), "Batch 2 oldest", 2_000),
    ];
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::Found {
            conversations: batch2,
            keys: Vec::new(),
            titles: Vec::new(),
            matched: Vec::new(),
            read: 5,
        },
    ));
    assert_eq!(
        RESUME_FULL_SORTS.with(Cell::get),
        sorts_before,
        "newest-first Found batches must append without full-sorting"
    );
    assert_eq!(app.resume_ui.selected_row().unwrap().card, selected_card);

    // Stream an out-of-order batch (interleaved timestamps + tie at 3_500):
    // should linear-merge without a full sort while keeping stable tie-breaking
    // (existing rows before incoming equal-timestamp rows).
    let batch3 = vec![
        found(dir_a.path(), "Late newest", 6_000),
        found(dir_a.path(), "Late tie 3500", 3_500),
        found(dir_b.path(), "Late oldest", 1_000),
    ];
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::Found {
            conversations: batch3,
            keys: Vec::new(),
            titles: Vec::new(),
            matched: Vec::new(),
            read: 8,
        },
    ));
    assert_eq!(
        RESUME_FULL_SORTS.with(Cell::get),
        sorts_before,
        "out-of-order Found batch must linear-merge without full-sorting"
    );

    let titles: Vec<&str> = app
        .resume_ui
        .rows
        .iter()
        .map(|row| row.title.as_str())
        .collect();
    assert_eq!(
        titles,
        vec![
            "Late newest",
            "Saved newer",
            "Saved older",
            "Batch 1 tie",
            "Batch 1 mid",
            "Late tie 3500",
            "Batch 1 other",
            "Batch 2 tie",
            "Batch 2 oldest",
            "Late oldest",
        ]
    );
    assert_eq!(app.resume_ui.selected_row().unwrap().card, selected_card);

    let (expected_visible, expected_counts) = resume_matches(
        &app.resume_ui.rows,
        "",
        &app.resume_ui.listening,
        app.resume_ui.scope.as_ref(),
        None,
    );
    assert_eq!(app.resume_ui.visible, expected_visible);
    assert_eq!(app.resume_ui.counts, expected_counts);
}

#[test]
fn prefix_narrowing_matches_full_scan_including_loose_survival_and_multiword() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let generation = reopen(&mut app);
    app.resume_ui.scope = Some(Scope {
        reach: Reach::Project,
        project: "proj".into(),
        roots: vec![dir_a.path().to_path_buf()],
        worktree: None,
        origin: Some(dir_a.path().to_path_buf()),
        places: Arc::default(),
    });

    let seed_entry = saved(dir_a.path());
    let seed = seed_entry.session.clone();
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::saved(Vec::new(), vec![seed]),
    ));

    let mut conversations = vec![
        // "ab" matches "abstract" as written (dropping "a_b_c" via keep_written),
        // then "abc" no longer matches "abstract" so "a_b_c" must survive as Loose!
        found(dir_a.path(), "abstract", 9_000),
        found(dir_a.path(), "a_b_c", 8_900),
        found(dir_b.path(), "a_b_c elsewhere", 8_800),
    ];
    for i in 0..40 {
        let dir = if i % 3 == 0 {
            dir_b.path()
        } else {
            dir_a.path()
        };
        conversations.push(found(
            dir,
            &format!("Check the build {i}"),
            5_000 - i as i64 * 10,
        ));
    }
    let _ = app.update_resume(Action::Indexed(
        generation,
        Progress::Found {
            conversations,
            keys: Vec::new(),
            titles: Vec::new(),
            matched: Vec::new(),
            read: 43,
        },
    ));

    let queries = [
        "a", "ab", "abc", "ab", "build", "build ", "build 1", "build 12", "build 2", "build", "",
    ];
    for reach in [Reach::Project, Reach::Everywhere] {
        app.resume_ui.scope.as_mut().unwrap().reach = reach;
        for query in queries {
            app.resume_ui.query = query.to_owned();
            app.refilter_resume();
            let (expected_visible, expected_counts) = resume_matches(
                &app.resume_ui.rows,
                query,
                &app.resume_ui.listening,
                app.resume_ui.scope.as_ref(),
                None,
            );
            assert_eq!(
                app.resume_ui.visible, expected_visible,
                "reach={reach:?} query={query:?}"
            );
            assert_eq!(
                app.resume_ui.counts, expected_counts,
                "reach={reach:?} query={query:?}"
            );
            if query == "abc" {
                assert!(
                    !app.resume_ui.visible.is_empty(),
                    "loose match 'a_b_c' must survive when written match 'abstract' drops out"
                );
            }
        }
    }

    // Verify identical normalized query ("build" -> "build ") evaluates zero rows,
    // and prefix extension ("build 1" -> "build 12") evaluates strictly fewer rows.
    app.resume_ui.query = "build".to_owned();
    app.refilter_resume();

    let evals_before = RESUME_FIT_EVALS.with(Cell::get);
    app.resume_ui.query = "build ".to_owned();
    app.refilter_resume();
    assert_eq!(
        RESUME_FIT_EVALS.with(Cell::get),
        evals_before,
        "trailing space keeps normalized query identical and reuses cached fits"
    );

    app.resume_ui.query = "build 1".to_owned();
    app.refilter_resume();

    let evals_before = RESUME_FIT_EVALS.with(Cell::get);
    app.resume_ui.query = "build 12".to_owned();
    app.refilter_resume();
    let narrowed_evals = RESUME_FIT_EVALS.with(Cell::get) - evals_before;
    assert!(
        narrowed_evals < app.resume_ui.rows.len(),
        "prefix extension evaluated {narrowed_evals} of {} rows",
        app.resume_ui.rows.len()
    );
}
