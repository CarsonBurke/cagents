use super::*;

/// What pressing the button labelled `label` in `login`'s row sends.
fn pressed_in_row(login: &Login, label: &str) -> Vec<Message> {
    pressed_in(login_row(login, false), label)
}

fn pressed_in(row: Element<'_, Message>, label: &str) -> Vec<Message> {
    use iced::advanced::{clipboard, mouse};
    use iced::runtime::{UserInterface, user_interface::Cache};

    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(
        row,
        iced::Size::new(1_100.0, 600.0),
        Cache::new(),
        &mut renderer,
    );
    ui.draw(
        &mut renderer,
        &cosmic::theme::active(),
        &iced::advanced::renderer::Style::default(),
        mouse::Cursor::Unavailable,
    );
    let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
    let bounds = tree
        .root()
        .iter()
        .chain(tree.children())
        .find(|node| node.node().label() == Some(label))
        .and_then(|node| node.node().bounds())
        .expect("the row offers it");
    let point = iced::Point::new(
        ((bounds.x0 + bounds.x1) / 2.0) as f32,
        ((bounds.y0 + bounds.y1) / 2.0) as f32,
    );
    let mut messages = Vec::new();
    let _ = ui.update(
        &[
            iced::Event::Mouse(mouse::Event::CursorMoved { position: point }),
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
        mouse::Cursor::Available(point),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    messages
}

fn codex_login(phase: LoginPhase) -> Login {
    Login {
        phase,
        ..Login::new(
            Provider::Codex,
            uuid::Uuid::from_u128(622),
            "/cagents-fixture/accounts/codex".into(),
        )
    }
}

/// The room a pane `width` wide leaves its rows.
fn room(width: f32) -> f32 {
    (width - 2.0 * crate::ui_controls::page_gutter(width)).min(MAX_WIDTH)
}

#[test]
fn a_blocked_login_row_sends_use_code_for_its_own_login() {
    let login = codex_login(LoginPhase::CallbackBlocked);
    assert!(matches!(
        pressed_in_row(&login, "Use a code instead").as_slice(),
        [Message::AccountUi(Action::UseCodeForBlockedLogin(key))] if *key == login.key
    ));
}

/// Only a sign-in that still waits on this computer's browser can go on with
/// a code instead.
#[test]
fn a_waiting_browser_sign_in_offers_a_code() {
    let login = codex_login(LoginPhase::Waiting);
    assert!(matches!(
        pressed_in(login_row(&login, true), "Use a code instead").as_slice(),
        [Message::AccountUi(Action::UseCodeInstead(key))] if *key == login.key
    ));
    let offers = |login: &Login, by_browser| {
        rendered_texts(login_row(login, by_browser), 1_100.0)
            .iter()
            .any(|text| text == "Use a code instead")
    };
    assert!(!offers(&login, false), "it has a code already");
    assert!(!offers(&codex_login(LoginPhase::Verifying), true));
}

#[test]
fn a_login_row_left_to_the_reader_says_what_to_do_next() {
    for (phase, caption) in [
        (
            LoginPhase::Unconfirmed,
            "Couldn't check which account signed in.",
        ),
        (LoginPhase::SaveFailed, "The account couldn't be saved."),
    ] {
        let login = codex_login(phase);
        assert_eq!(login_caption(&login), caption);
        assert!(matches!(
            pressed_in_row(&login, "Try again").as_slice(),
            [Message::AccountUi(Action::CheckLogin(key))] if *key == login.key
        ));
        assert!(matches!(
            pressed_in_row(&login, "Leave it for later").as_slice(),
            [Message::AccountUi(Action::CancelLogin(key))] if *key == login.key
        ));
    }
    let login = codex_login(LoginPhase::Unfinished);
    assert_eq!(
        login_caption(&login),
        "The sign-in didn't finish. Try again from its tab."
    );
    assert!(matches!(
        pressed_in_row(&login, "Cancel sign-in").as_slice(),
        [Message::AccountUi(Action::CancelLogin(key))] if *key == login.key
    ));
}

#[test]
fn a_sign_in_waiting_to_be_asked_again_no_longer_points_at_its_terminal() {
    let mut login = Login {
        provider: Provider::Codex,
        key: uuid::Uuid::from_u128(1),
        home: "/cagents-fixture/accounts/codex/1".into(),
        phase: LoginPhase::Waiting,
        attempts: 0,
        asked_of: None,
        next_check: 0,
        started_at: 0,
        recovered: false,
        after_busy: false,
        duplicate_of: None,
        refusal_noticed: false,
        discard_failures: 0,
        discard_cancelled_code: false,
    };
    assert!(login_caption(&login).starts_with("Finish in the terminal"));
    // Between asks the phase is `Waiting` again, with the terminal ended.
    login.attempts = 1;
    assert_eq!(login_caption(&login), "Checking which account signed in…");
}

#[test]
fn a_narrowing_list_drops_the_least_useful_columns_then_stacks() {
    let wide = layout(1_400.0);
    assert_eq!(wide.columns, Column::ORDER.to_vec());
    assert_eq!(wide.meter, METER_WIDTH);
    assert!(!wide.stacked && !wide.compact_toolbar && !wide.tight_meters());

    let mut previous = wide.columns.len();
    let mut dropped = Vec::new();
    for width in (300..1_400).rev().step_by(10) {
        let width = width as f32;
        let layout = layout(width);
        assert!(layout.columns.len() <= previous, "{width}");
        previous = layout.columns.len();
        for column in Column::ORDER {
            if !layout.columns.contains(&column) && !dropped.contains(&column) {
                dropped.push(column);
            }
        }
        // Never a row with no room for the account's name: its figures
        // move under it instead.
        if !layout.stacked {
            let fixed = 2.0 * ROW_INSET
                + LEADING_WIDTH
                + ACTIONS_WIDTH
                + layout.meters_width()
                + 3.0 * COLUMN_SPACING;
            assert!(
                room(width) - fixed >= ACCOUNT_MIN_WIDTH - 0.01,
                "{width}: {layout:?}"
            );
        }
    }
    assert_eq!(dropped, Column::DROP_ORDER.to_vec());
    // The week and session stay, on narrower meters, before they stack.
    let narrow = layout(640.0);
    assert_eq!(narrow.columns, [Column::Weekly, Column::Session]);
    assert_eq!(narrow.meter, NARROW_METER_WIDTH);
    assert!(!narrow.stacked);
    // A narrower meter has no room for when its window resets beside when
    // it runs out.
    assert!(narrow.tight_meters());
    let stacked = layout(520.0);
    assert_eq!(stacked.columns, [Column::Weekly, Column::Session]);
    assert!(stacked.stacked && !stacked.compact_toolbar);
    assert!(layout(400.0).compact_toolbar);
}

#[test]
fn providers_that_report_no_usage_share_one_compact_list() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let muse = Account::system(Provider::Muse).id();
    let now = app.account_ui.now_ms;
    let account = app
        .account_ui
        .account_mut(&muse)
        .expect("Muse's own login is tracked");
    account.usage_for_test().present = true;
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
    snapshot.detail = None;
    account.usage_for_test().snapshot = Some(snapshot);
    let (providers, _) = table_layout(&app.account_ui, 1_200.0);
    assert!(providers.contains(&Provider::Muse), "{providers:?}");
    let texts = rendered_texts(table(&app, 1_200.0), 1_200.0);
    // Listed once, with no heading of its own over nothing to title.
    assert_eq!(
        texts
            .iter()
            .filter(|text| *text == Provider::Muse.label())
            .count(),
        1,
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|text| text == "Usage not reported"),
        "{texts:?}"
    );
}

/// A provider without a heading still has Rename, a project's choice and
/// failed checks in its row: each shows there as it does in a figured one.
#[test]
fn a_provider_that_reports_no_usage_shows_its_rename_project_and_failed_check() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let muse = Account::system(Provider::Muse);
    let now = app.account_ui.now_ms;
    let state = app
        .account_ui
        .account_mut(&muse.id())
        .expect("Muse's own login is tracked");
    state.usage_for_test().present = true;
    state.usage_for_test().snapshot = Some(UsageSnapshot::state(UsageStatus::Ok, "", now));
    let project = (
        crate::model::ProjectId::new(),
        "Fixture",
        Path::new("/fixture"),
    );
    let list = |app: &Cagents, width: f32| {
        let layout = layout(width);
        assert_eq!(layout.stacked, width < 500.0);
        rendered_texts(
            unreported_list(app, &[Provider::Muse], &layout, Some(project))
                .expect("Muse has a row"),
            width,
        )
    };
    let shows = |texts: &[String], words: &str| texts.iter().any(|text| text.contains(words));
    let hint = "Enter to save, Escape to cancel";
    for width in [1_200.0, 400.0] {
        let texts = list(&app, width);
        for absent in ["Fixture", "Muse did not answer", hint, "Try again"] {
            assert!(!shows(&texts, absent), "{width}: {texts:?}");
        }
    }

    app.choose_accounts_for_test(|registry| {
        registry.set_label(&muse, Some("Personal".into()));
        registry.set_project_default(Path::new("/fixture"), &muse);
    });
    app.account_ui
        .account_mut(&muse.id())
        .unwrap()
        .usage_for_test()
        .failure = Some("Muse did not answer within 30 seconds".into());
    for width in [1_200.0, 400.0] {
        let texts = list(&app, width);
        for shown in [
            "Muse · Personal",
            "Fixture",
            "Usage not reported",
            "Check failed: Muse did not answer within 30 seconds",
            "Try again",
        ] {
            assert!(shows(&texts, shown), "{width}, {shown}: {texts:?}");
        }
        // There were no figures to show in the first place.
        assert!(!shows(&texts, "figures"), "{width}: {texts:?}");
    }

    drop(app.update_account_ui(Action::Rename(muse.id())));
    for width in [1_200.0, 400.0] {
        let texts = list(&app, width);
        assert!(shows(&texts, hint), "{width}: {texts:?}");
    }
}

/// A long name shortens in a wide row as in a narrow one: the way to check
/// again after a failure keeps its room.
#[test]
fn a_long_name_leaves_a_provider_without_figures_its_remedy() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let muse = Account::system(Provider::Muse);
    let state = app
        .account_ui
        .account_mut(&muse.id())
        .expect("Muse's own login is tracked");
    state.usage_for_test().present = true;
    state.usage_for_test().snapshot = None;
    state.usage_for_test().failure = Some("Muse did not answer within 30 seconds".into());
    app.choose_accounts_for_test(|registry| {
        registry.set_project_default(Path::new("/fixture"), &muse);
    });
    let project = (
        crate::model::ProjectId::new(),
        "Fixture",
        Path::new("/fixture"),
    );
    let width = 640.0;
    let layout = layout(width);
    assert!(!layout.stacked);
    let mut retry = |name: &str| {
        app.choose_accounts_for_test(|registry| registry.set_label(&muse, Some(name.into())));
        let list = unreported_list(&app, &[Provider::Muse], &layout, Some(project))
            .expect("Muse has a row");
        accessible(list, iced::Size::new(width, 200.0))
            .into_iter()
            .filter(|(label, ..)| label == "Try again")
            .map(|(_, bounds, _)| bounds)
            .find(|bounds| bounds.width > 0.0)
            .expect("the check can be tried again")
    };
    // It stands in the same place on every row, as the other accounts' do.
    let short = retry("Me");
    assert_eq!(
        retry("a-very-long-login-name-for-one-person@a-long-domain.example.test"),
        short
    );
}

/// Each agent is one line that signs in, or that installs what is missing,
/// and the folder waits while another one is being added.
#[test]
fn the_add_menu_is_one_line_for_each_way_to_add() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let texts = |app: &Cagents| rendered_texts(add_menu(&app.account_ui), ADD_MENU_WIDTH);
    assert_eq!(
        texts(&app),
        ["Claude", "Codex", "Antigravity", "From a folder…"]
    );
    app.account_ui.installed.insert(Provider::Codex, false);
    app.account_ui.installed_provisional = false;
    assert_eq!(
        texts(&app),
        [
            "Claude",
            "Codex",
            "Install",
            "Antigravity",
            "From a folder…"
        ]
    );
    assert!(matches!(
        pressed_in(add_menu(&app.account_ui), "Codex").as_slice(),
        [Message::AccountUi(Action::Install(Provider::Codex))]
    ));
    assert!(matches!(
        pressed_in(add_menu(&app.account_ui), "Claude").as_slice(),
        [Message::AccountUi(Action::Add {
            provider: Provider::Claude,
            device: false
        })]
    ));
    app.account_ui.table.linking = true;
    assert!(texts(&app).contains(&"Another folder is still being added".to_owned()));
    let waiting: Vec<_> = accessible(add_menu(&app.account_ui), iced::Size::new(420.0, 900.0))
        .into_iter()
        .filter(|(_, _, enabled)| !enabled)
        .map(|(label, ..)| label)
        .collect();
    assert!(waiting.iter().any(|label| label == "From a folder…"));
}

/// The form lists the folders that were found, and asks for the agent only
/// where one can't tell whose it is.
#[test]
fn the_folder_form_asks_for_the_agent_only_when_the_files_do_not_tell() {
    let app = crate::app::tests::context_inspector_test_app(false);
    let mut link = Link {
        found: vec![(Provider::Claude, "/fixture/.claude-work".into())],
        ..Link::default()
    };
    let question = "Which agent is this folder for?".to_owned();
    let texts = rendered_texts(link_form(&app.account_ui, &link), 700.0);
    assert!(texts.contains(&"/fixture/.claude-work".to_owned()));
    assert!(!texts.contains(&question));
    assert!(matches!(
        pressed_in(link_form(&app.account_ui, &link), "/fixture/.claude-work").as_slice(),
        [Message::AccountUi(Action::LinkFound(Provider::Claude, path))]
            if path == Path::new("/fixture/.claude-work")
    ));
    link.ask = true;
    let texts = rendered_texts(link_form(&app.account_ui, &link), 700.0);
    assert!(texts.contains(&question));
    assert!(texts.contains(&"Antigravity".to_owned()));
}

#[test]
fn model_pools_are_lines_of_their_own_in_the_session_and_week_columns() {
    let mut agy = account_with(Provider::Antigravity, 1, Some((0.86, 500)));
    let snapshot = agy.usage_for_test().snapshot.as_mut().unwrap();
    let pooled = |pool: &str, period: &str, used: f32, span: u64| UsageWindow {
        key: format!("agy:{pool}:{period}"),
        kind: account::WindowKind::Scoped,
        label: format!("{pool} · {period}"),
        used,
        resets_at: None,
        span_secs: Some(span),
        binding: false,
    };
    snapshot.windows = vec![
        pooled("Gemini Models", "5-hour", 0.35, 5 * 3_600),
        pooled("Gemini Models", "Weekly", 0.19, 7 * 86_400),
        pooled("Claude and GPT models", "5-hour", 0.86, 5 * 3_600),
    ];
    snapshot.status = UsageStatus::Warning;
    let state = State {
        accounts: vec![agy],
        ..State::default()
    };
    let account = &state.accounts[0];
    assert_eq!(
        model_pools_of(account),
        ["Gemini Models", "Claude and GPT models"]
    );
    let snapshot = figures(account).unwrap();
    let used = |pool, session| pool_window(snapshot, pool, session).map(|window| window.used);
    assert_eq!(used("Gemini Models", true), Some(0.35));
    assert_eq!(used("Gemini Models", false), Some(0.19));
    assert_eq!(used("Claude and GPT models", true), Some(0.86));
    assert_eq!(used("Claude and GPT models", false), None);
    // No "Model week" column of a pool's figures: they are the pools'
    // own, under their names, with Week first.
    assert_eq!(
        shown_columns(&state, &[Provider::Antigravity]),
        [Column::Weekly, Column::Session]
    );
    // A warning from the other pool is not Gemini's.
    let gemini = &snapshot.windows[0];
    assert_eq!(account.usage_tone(gemini, 1_000), ChipTone::Current);
    let tight = &snapshot.windows[2];
    assert_eq!(account.usage_tone(tight, 1_000), ChipTone::Low);
}

#[test]
fn a_provider_warning_tones_only_the_window_it_leads_with() {
    let resets_at = unix_seconds(1_000) + 3_600;
    let mut account = account_with(Provider::Codex, 1, Some((0.95, resets_at)));
    {
        let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
        snapshot.status = UsageStatus::Warning;
        snapshot.windows.push(UsageWindow {
            key: "week".into(),
            kind: account::WindowKind::Weekly,
            label: "Week".into(),
            used: 0.2,
            resets_at: Some(resets_at + 86_400),
            span_secs: None,
            binding: false,
        });
    }
    let snapshot = figures(&account).unwrap();
    let (session, week) = (&snapshot.windows[0], &snapshot.windows[1]);
    assert_ne!(account.usage_tone(session, 1_000), ChipTone::Current);
    // 80% of the week left is not running low because the session is.
    assert_eq!(account.usage_tone(week, 1_000), ChipTone::Current);

    // Without a forecast, a non-lead shorter limit does not get a "Running
    // low" badge or accessible label even at 5% left; it only has its own
    // countdown in ordinary ink. A leading window (such as the week when low, or a
    // session-only account) carries "Running low" and its reset beside a glyph.
    let window_meter = |acc: &AccountState, window: &UsageWindow, narrow: bool| {
        meter(
            Ok(window),
            None,
            None,
            1_000,
            AccountUsageDisplay::Left,
            Some(acc),
            false,
            narrow,
        )
    };
    let label = |acc: &AccountState, window| {
        accessible(
            window_meter(acc, window, false),
            iced::Size::new(240.0, 60.0),
        )
        .into_iter()
        .map(|(label, _, _)| label)
        .collect::<Vec<_>>()
        .join("\n")
    };
    assert!(
        !label(&account, session).contains("Running low"),
        "{}",
        label(&account, session)
    );
    assert!(
        !label(&account, week).contains("Running low"),
        "{}",
        label(&account, week)
    );
    let session_countdown = reset_countdown(session, 1_000).unwrap();
    let texts = rendered_texts(window_meter(&account, session, false), METER_WIDTH);
    assert!(texts.contains(&session_countdown), "{texts:?}");
    assert!(
        !texts.iter().any(|text| text.starts_with("resets ")),
        "shorter limit does not show a Running low warning badge: {texts:?}"
    );

    // When the leading window itself (here, the week) is low, it warns with
    // its reset beside a glyph, which a screen reader hears as "Running low".
    let mut low_week = account_with(Provider::Codex, 11, Some((0.2, resets_at)));
    {
        let snapshot = low_week.usage_for_test().snapshot.as_mut().unwrap();
        snapshot.status = UsageStatus::Warning;
        snapshot.windows.push(UsageWindow {
            key: "week".into(),
            kind: account::WindowKind::Weekly,
            label: "Week".into(),
            used: 0.95,
            resets_at: Some(resets_at + 86_400),
            span_secs: None,
            binding: false,
        });
    }
    let lead_week = &figures(&low_week).unwrap().windows[1];
    assert!(
        label(&low_week, lead_week).contains("Running low"),
        "{}",
        label(&low_week, lead_week)
    );
    let countdown = reset_countdown(lead_week, 1_000).unwrap();
    let unscheduled = UsageWindow {
        resets_at: None,
        ..lead_week.clone()
    };
    let passed = UsageWindow {
        resets_at: Some(0),
        ..lead_week.clone()
    };
    for narrow in [false, true] {
        let texts = rendered_texts(window_meter(&low_week, lead_week, narrow), METER_WIDTH);
        let warns = if narrow {
            countdown.clone()
        } else {
            format!("resets {countdown}")
        };
        assert!(texts.contains(&warns), "{narrow}: {texts:?}");
        assert!(
            !texts.iter().any(|text| text.contains("low")),
            "{narrow}: {texts:?}"
        );
        // A reading may still carry a reset that has passed.
        let texts = rendered_texts(window_meter(&low_week, &passed, narrow), METER_WIDTH);
        assert!(texts.contains(&"reset".to_owned()), "{narrow}: {texts:?}");
        // With no reset to give, the word stands in for it.
        let texts = rendered_texts(window_meter(&low_week, &unscheduled, narrow), METER_WIDTH);
        assert!(texts.contains(&"low".to_owned()), "{narrow}: {texts:?}");
    }

    // A warning a model's own allowance explains is not the session's.
    let mut account = account_with(Provider::Claude, 2, Some((0.1, resets_at)));
    {
        let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
        snapshot.status = UsageStatus::Warning;
        snapshot.windows.push(UsageWindow {
            key: "model-week".into(),
            kind: account::WindowKind::Scoped,
            label: "Model week".into(),
            used: 0.8,
            resets_at: Some(resets_at + 86_400),
            span_secs: None,
            binding: false,
        });
    }
    let snapshot = figures(&account).unwrap();
    assert_eq!(
        account.usage_tone(&snapshot.windows[0], 1_000),
        ChipTone::Current
    );
    assert_eq!(
        account.usage_tone(&snapshot.windows[1], 1_000),
        ChipTone::Low
    );
}

#[test]
fn columns_no_listed_account_reports_are_left_out() {
    let mut weekly = account_with(Provider::Claude, 1, Some((0.4, 500)));
    weekly.usage_for_test().snapshot.as_mut().unwrap().windows[0].kind =
        account::WindowKind::Weekly;
    let mut state = State {
        accounts: vec![account_with(Provider::Codex, 2, None)],
        ..State::default()
    };
    let providers = [Provider::Claude, Provider::Codex];
    // With no figures anywhere, the week and session keep their room
    // for what each row says in their place.
    assert_eq!(
        shown_columns(&state, &providers),
        [Column::Weekly, Column::Session]
    );
    state.accounts.insert(0, weekly);
    // No session, model window or extra usage anywhere.
    assert_eq!(shown_columns(&state, &providers), [Column::Weekly]);
    // One account starting a session window brings the column back for
    // every group.
    state
        .accounts
        .push(account_with(Provider::Codex, 3, Some((0.1, 900))));
    assert_eq!(
        shown_columns(&state, &providers),
        [Column::Weekly, Column::Session]
    );
    // An account the pane does not list does not keep a column.
    state.accounts[2] = AccountState::new(Account::system(Provider::Codex));
    assert!(!shown_columns(&state, &providers).contains(&Column::Session));
}

/// A figure an account has none of is a dash beside the others' figures,
/// which says why.
#[test]
fn a_missing_figure_says_why() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let id = Account::system(Provider::Claude).id();
    app.account_ui.set_session_usage_fixture(&id, Some(0.4));
    let account = app.account_ui.account(&id).unwrap();
    let columns = [Column::Weekly, Column::Session, Column::Credits];
    let labels: Vec<String> = accessible(
        row(
            &app,
            account,
            &layout_of(1_200.0, &columns),
            None,
            None,
            None,
        ),
        iced::Size::new(1_160.0, 200.0),
    )
    .into_iter()
    .map(|(label, _, _)| label)
    .collect();
    for reason in [
        "Claude Code reported no weekly limit for this account",
        "Claude Code reported no extra usage for this account",
    ] {
        assert!(labels.iter().any(|label| label == reason), "{labels:?}");
    }
    assert!(
        !labels.iter().any(|label| label.contains("5-hour limit")),
        "{labels:?}"
    );
}

/// A provider's heading titles the figures beneath it, so it has no titles
/// while there are none. Accounts are added from the pane's one Add account.
#[test]
fn a_heading_titles_only_figures_and_adds_no_account() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let id = Account::system(Provider::Claude).id();
    let width = 1_200.0;
    let texts = |app: &Cagents| {
        let (_, layout) = table_layout(&app.account_ui, width);
        assert!(!layout.stacked);
        rendered_texts(group(app, Provider::Claude, &layout, None), room(width))
    };
    app.account_ui.set_session_usage_fixture(&id, Some(0.4));
    let figures = texts(&app);
    assert!(figures.contains(&"5-hour".to_owned()), "{figures:?}");

    let account = app.account_ui.account_mut(&id).unwrap();
    account.usage_for_test().snapshot = None;
    account.usage_for_test().failure = Some(account::claude::USAGE_UNREAD.into());
    let failed = texts(&app);
    assert!(
        failed.contains(&"Couldn't check usage".to_owned()),
        "{failed:?}"
    );
    assert!(
        !failed
            .iter()
            .any(|text| text == "5-hour" || text == "Week" || text.contains("could not read")),
        "{failed:?}"
    );

    let adds = accessible(table(&app, width), iced::Size::new(width, 2_000.0))
        .into_iter()
        .filter(|(label, _, _)| label.starts_with("Add "))
        .map(|(label, _, _)| label)
        .collect::<Vec<_>>();
    assert!(
        !adds.is_empty() && adds.iter().all(|label| label == "Add account"),
        "{adds:?}"
    );
}

/// Archived accounts are folded away under their own heading, and each then
/// says whose it is and offers Restore.
#[test]
fn archived_accounts_are_folded_away_until_asked_for() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    assert!(archived_section(&app.account_ui).is_none());
    let id = app.account_ui.add_managed_fixture(Provider::Codex, 8);
    let key = app
        .account_ui
        .account(&id)
        .and_then(|account| account.account.registry_key())
        .unwrap();
    let mut registry = app.account_ui.registry.clone();
    assert!(registry.archive_duplicate(key, &Account::system(Provider::Codex)));
    app.account_ui.registry = registry;
    let labels = |app: &Cagents| -> Vec<String> {
        accessible(
            archived_section(&app.account_ui).expect("the section is offered"),
            iced::Size::new(1_160.0, 200.0),
        )
        .into_iter()
        .map(|(label, _, _)| label)
        .collect()
    };
    let restore = format!("Restore {}@example.com", uuid::Uuid::from_u128(8));
    let folded = labels(&app);
    assert!(
        folded.iter().any(|label| label == "Show archived accounts"),
        "{folded:?}"
    );
    assert!(!folded.contains(&restore), "{folded:?}");
    drop(app.update(Message::AccountUi(Action::ShowArchived(true))));
    let shown = labels(&app);
    assert!(shown.contains(&restore), "{shown:?}");
}

#[test]
fn an_antigravity_plan_badge_drops_the_name_its_heading_already_gives() {
    assert_eq!(short_plan(Provider::Antigravity, "Google AI Pro"), "Pro");
    assert_eq!(
        short_plan(Provider::Antigravity, "Google AI Ultra"),
        "Ultra"
    );
    assert_eq!(
        short_plan(Provider::Antigravity, "Google AI "),
        "Google AI "
    );
    assert_eq!(short_plan(Provider::Antigravity, "Free"), "Free");
    assert_eq!(
        short_plan(Provider::Claude, "Google AI Pro"),
        "Google AI Pro"
    );
}

fn account_with(provider: Provider, key: u128, left: Option<(f32, i64)>) -> AccountState {
    let account = if key == 0 {
        Account::system(provider)
    } else {
        Account::managed(
            provider,
            uuid::Uuid::from_u128(key),
            PathBuf::from(format!("/accounts/{key}")),
        )
    };
    let mut state = AccountState::new(account);
    state.usage_for_test().present = true;
    state.usage_for_test().snapshot = left.map(|(used, resets_at)| {
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", 1_000);
        snapshot.detail = None;
        snapshot.windows = vec![UsageWindow {
            key: "session".into(),
            kind: account::WindowKind::Session,
            label: "Session".into(),
            used,
            resets_at: Some(resets_at),
            span_secs: None,
            binding: false,
        }];
        snapshot
    });
    state
}

#[test]
fn rows_sort_by_headroom_reset_or_name_with_unknowns_last() {
    let state = State {
        accounts: vec![
            account_with(Provider::Claude, 0, None),
            account_with(Provider::Claude, 1, Some((0.9, 500))),
            account_with(Provider::Claude, 2, Some((0.2, 900))),
            account_with(Provider::Claude, 3, Some((0.5, 100))),
        ],
        // Before any window resets.
        now_ms: 1_000,
        ..State::default()
    };
    let keys = |sort| {
        rows(&state, Provider::Claude, sort)
            .iter()
            .map(|row| row.account.registry_key().map_or(0, |key| key.as_u128()))
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(Sort::Headroom), [2, 3, 1, 0]);
    assert_eq!(keys(Sort::Reset), [3, 1, 2, 0]);
    // Every managed account is "Claude account" until it is named or
    // its address is known; the system account is named for its CLI.
    assert_eq!(keys(Sort::Name)[0], 1);
    assert_eq!(*keys(Sort::Name).last().unwrap(), 0);
}

#[test]
fn session_out_account_keeps_its_week_bar_and_stays_in_week_order() {
    let mut usable = account_with(Provider::Claude, 1, Some((0.2, 500)));
    usable
        .usage_for_test()
        .snapshot
        .as_mut()
        .unwrap()
        .windows
        .push(UsageWindow {
            key: "weekly".into(),
            kind: account::WindowKind::Weekly,
            label: "Weekly".into(),
            used: 0.52,
            resets_at: Some(500_000),
            span_secs: Some(7 * 86_400),
            binding: false,
        });
    let mut session_out = account_with(Provider::Claude, 2, Some((1.0, 500)));
    let snapshot = session_out.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.windows.push(UsageWindow {
        key: "weekly".into(),
        kind: account::WindowKind::Weekly,
        label: "Weekly".into(),
        used: 0.38,
        resets_at: Some(500_000),
        span_secs: Some(7 * 86_400),
        binding: false,
    });
    snapshot.status = UsageStatus::Limited;

    let mut state = State {
        accounts: vec![session_out, usable],
        now_ms: 1_000,
        ..State::default()
    };
    // The shorter limit never moves an account: 62% week stays ahead of 48%
    // week even while its session is out.
    let sorted: Vec<u128> = rows(&state, Provider::Claude, Sort::Headroom)
        .iter()
        .map(|row| row.account.registry_key().unwrap().as_u128())
        .collect();
    assert_eq!(sorted, [2, 1]);
    // Session-out account with 62% week left keeps its meter bars rather than
    // collapsing into a single "Out of usage" problem banner.
    assert!(problem(&state, &state.accounts[0], state.now_ms).is_none());
    // Its session meter says "out · …" without a "Running low" badge or label.
    let session_win = &figures(&state.accounts[0]).unwrap().windows[0];
    let session_el = meter(
        Ok(session_win),
        None,
        None,
        state.now_ms,
        AccountUsageDisplay::Left,
        Some(&state.accounts[0]),
        false,
        false,
    );
    let labels = accessible(session_el, iced::Size::new(240.0, 60.0))
        .into_iter()
        .map(|(label, _, _)| label)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!labels.contains("Running low"), "{labels}");

    // When ordinary usage is still allowed, a 100% shorter limit does not say "out".
    state.accounts[0]
        .usage_for_test()
        .snapshot
        .as_mut()
        .unwrap()
        .ordinary_usage_allowed = Some(true);
    let allowed_win = &figures(&state.accounts[0]).unwrap().windows[0];
    let allowed_texts = rendered_texts(
        meter(
            Ok(allowed_win),
            None,
            None,
            state.now_ms,
            AccountUsageDisplay::Left,
            Some(&state.accounts[0]),
            false,
            false,
        ),
        METER_WIDTH,
    );
    assert!(
        !allowed_texts.iter().any(|text| text.starts_with("out")),
        "{allowed_texts:?}"
    );
}

#[test]
fn a_figure_that_is_not_a_number_sorts_after_those_that_are() {
    let state = State {
        accounts: vec![
            account_with(Provider::Claude, 1, Some((0.9, 500))),
            account_with(Provider::Claude, 2, Some((f32::NAN, 900))),
            account_with(Provider::Claude, 3, Some((0.2, 100))),
        ],
        now_ms: 1_000,
        ..State::default()
    };
    let last = rows(&state, Provider::Claude, Sort::Headroom)
        .last()
        .and_then(|row| row.account.registry_key())
        .map(|key| key.as_u128());
    assert_eq!(last, Some(2));
}

#[test]
fn an_absent_system_account_is_not_listed_but_a_managed_one_always_is() {
    let mut state = State::default();
    let mut system = account_with(Provider::Codex, 0, None);
    system.usage_for_test().present = false;
    let mut managed = account_with(Provider::Codex, 7, None);
    managed.usage_for_test().present = false;
    state.accounts = vec![system, managed];
    let listed = rows(&state, Provider::Codex, Sort::Name);
    assert_eq!(listed.len(), 1);
    assert!(!listed[0].account.is_system());
}

#[test]
fn failed_system_rows_keep_their_reason_and_retry_at_every_width() {
    for provider in [Provider::Claude, Provider::Codex] {
        for width in [300.0, 380.0, 500.0, 1_200.0] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            app.account_ui.now_ms = 1_790_000_000_000;
            let now = app.account_ui.now_ms;
            let managed = app.account_ui.add_managed_fixture(provider, 1938006);
            app.account_ui
                .set_fixture_label(&managed, Some("Other account"));
            app.account_ui
                .registry
                .set_default(&Account::system(provider));
            let completed = app.account_ui.account_mut(&managed).unwrap();
            // Synthetic completed-check timing keeps only the System row's
            // Refresh enabled; no provider future runs in this widget test.
            completed.schedule_for_test().start(Trigger::Manual, now);
            completed.schedule_for_test().succeed(now);
            assert!(!completed.schedule().in_flight(now));
            assert!(!completed.schedule().manual_ready(now));
            let id = Account::system(provider).id();
            let account = app.account_ui.account_mut(&id).unwrap();
            // A first failed check has no quota or reported identity. This
            // fixture exercises only the actual table's labels and input.
            account.usage_for_test().present = false;
            account.usage_for_test().snapshot = None;
            account.usage_for_test().identity = None;
            account.usage_for_test().failure = Some("The provider returned no usable quota".into());

            let size = iced::Size::new(width, 600.0);
            let nodes = accessible(table(&app, width), size);
            let labels = nodes
                .iter()
                .map(|(label, _, _)| label.as_str())
                .collect::<Vec<_>>();
            assert!(labels.contains(&"Other account"), "{provider:?} {width}");
            // Both listed rows keep the choice, the system login chosen.
            assert_eq!(
                labels
                    .iter()
                    .filter(|label| label.starts_with("Start new chats on "))
                    .count(),
                2,
                "{provider:?} {width}: {labels:?}"
            );
            // Every width says that the check failed, in the figures'
            // place, and why beneath the row, without saying it twice.
            for expected in [
                "Couldn't check usage",
                "The provider returned no usable quota",
            ] {
                assert!(
                    labels.contains(&expected),
                    "{provider:?} {width}: {expected}: {labels:?}"
                );
            }
            // "Try again" is the row's one way to retry, and there is
            // no refresh control at all.
            assert!(
                !labels.contains(&"Check now"),
                "{provider:?} {width}: {labels:?}"
            );
            {
                let label = "Try again";
                let (_, bounds, enabled) = nodes
                    .iter()
                    .find(|(name, _, _)| name == label)
                    .unwrap_or_else(|| panic!("{provider:?} {width}: {label}: {labels:?}"));
                assert!(enabled, "{provider:?} {width}: {label}");
                assert!(
                    bounds.x.is_finite()
                        && bounds.y.is_finite()
                        && bounds.x >= 0.0
                        && bounds.x + bounds.width <= width + 0.1
                        && bounds.y >= 0.0
                        && bounds.y + bounds.height <= 600.0,
                    "{provider:?} {width}: {label}'s whole target stays inside the pane"
                );
                let messages = press(table(&app, width), size, label);
                assert!(
                    matches!(messages.as_slice(), [Message::AccountUi(Action::Refresh(actual))] if actual == &id),
                    "{provider:?} {width}: {label} retries the original account"
                );
            }
        }
    }
}

#[test]
fn evidence_account_label_and_rename_field_hide_complete_mailboxes() {
    use iced::{
        Size,
        advanced::{mouse, renderer::Style},
        runtime::{UserInterface, user_interface::Cache},
    };

    let mut renderer = crate::app::tests::headless_renderer();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.account_ui.alias_addresses_for_test();
    let id = Account::system(Provider::Codex).id();
    for (mailbox, redact) in [
        (r#""Sample @ work"@example.com"#, true),
        ("$sample@example.com", true),
        (r#""Sample @ work"@example.test"#, false),
    ] {
        let label = format!("Work <{mailbox}>");
        app.account_ui.set_fixture_label(&id, Some(&label));
        let alias = app.account_ui.display_address(mailbox);
        let shown = format!("Work <{alias}>");
        for renaming in [false, true] {
            let expected_label = if renaming {
                format!("Name for {shown}")
            } else {
                shown.clone()
            };
            app.account_ui.table.rename = renaming.then(|| (id.clone(), label.clone()));
            let account = app.account_ui.account(&id).unwrap();
            let mut ui = UserInterface::build(
                account_cell(&app, account, None),
                Size::new(500.0, 200.0),
                Cache::new(),
                &mut renderer,
            );
            ui.draw(
                &mut renderer,
                &cosmic::theme::active(),
                &Style::default(),
                mouse::Cursor::Unavailable,
            );
            let accessible = ui.a11y_nodes(mouse::Cursor::Unavailable);
            let entry = accessible
                .root()
                .iter()
                .chain(accessible.children())
                .map(|node| node.node())
                .find(|node| node.label() == Some(expected_label.as_str()))
                .expect("the account label uses the identity alias");
            let expected_value = if redact {
                "•".repeat(label.chars().count())
            } else {
                label.clone()
            };
            assert_eq!(entry.value(), renaming.then_some(expected_value.as_str()));
        }
    }
}

/// What `element` says to a screen reader by itself, as it comes.
fn said(mut element: Element<'_, Message>) -> Vec<String> {
    let nodes = crate::app::tests::accessible_nodes(
        &mut element,
        &crate::app::tests::headless_renderer(),
        iced::Size::new(500.0, 200.0),
    );
    nodes
        .iter()
        .map(|node| node.node())
        .filter(|node| node.role() == iced_accessibility::accesskit::Role::Status)
        .filter_map(|node| node.label().map(str::to_owned))
        .collect()
}

/// A name another account has is refused as it is typed, in a caption the
/// keyboard isn't on.
#[test]
fn a_name_already_taken_is_said_as_it_is_typed() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let id = app.account_ui.add_managed_fixture(Provider::Codex, 41);
    let other = app.account_ui.add_managed_fixture(Provider::Codex, 42);
    app.account_ui.set_fixture_label(&other, Some("Work"));
    let mut typed = |name: &str| {
        app.account_ui.table.rename = Some((id.clone(), name.to_owned()));
        said(account_cell(
            &app,
            app.account_ui.account(&id).unwrap(),
            None,
        ))
    };
    assert!(typed("Wor").is_empty());
    assert_eq!(typed("Work"), [NAME_TAKEN]);
}

/// A sign-in says each step that lasts as it comes to it, and at once why it
/// stopped at a busy port. Its row opens with the terminal the person asked
/// for, and a notice tells of one that couldn't be discarded.
#[test]
fn a_sign_in_says_the_steps_it_goes_through() {
    let mut listener = crate::app::tests::Listener::new();
    let steps: [(LoginPhase, u64, &[&str]); 6] = [
        (LoginPhase::Waiting, 1_000, &[]),
        (LoginPhase::Verifying, 100, &[]),
        (
            LoginPhase::Verifying,
            1_000,
            &["Checking which account signed in…"],
        ),
        (
            LoginPhase::CallbackBlocked,
            100,
            &[account::login::PORT_BUSY],
        ),
        (LoginPhase::CodeStarted, 1_000, &["Code sign-in started."]),
        (LoginPhase::DiscardFailed, 1_000, &[]),
    ];
    for (phase, millis, heard) in steps {
        let step = format!("{phase:?} for {millis} ms");
        let login = Login {
            phase,
            ..Login::new(
                Provider::Codex,
                uuid::Uuid::from_u128(43),
                "/cagents-fixture/accounts/codex".into(),
            )
        };
        assert_eq!(
            listener.hears(login_row(&login, false), Duration::from_millis(millis)),
            heard,
            "{step}"
        );
    }
}

#[test]
fn a_failed_check_keeps_usage_and_explains_it_in_wide_and_narrow_rows() {
    use iced::advanced::{
        Layout as WidgetLayout, layout,
        widget::{Operation, Tree},
    };

    #[derive(Default)]
    struct Texts(Vec<(String, iced::Rectangle)>);
    impl Operation for Texts {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
            self.0.push((text.to_owned(), bounds));
        }
    }
    let renderer = crate::app::tests::headless_renderer();
    let measure = |app: &Cagents, id: &AccountId, width: f32| {
        let mut element = row(
            app,
            app.account_ui.account(id).unwrap(),
            &layout(width),
            None,
            None,
            None,
        );
        let mut tree = Tree::new(element.as_widget());
        let available = room(width);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(available, 900.0)),
        );
        let mut texts = Texts::default();
        element
            .as_widget_mut()
            .operate(&mut tree, WidgetLayout::new(&node), &renderer, &mut texts);
        (texts.0, node.size(), node.children()[0].bounds())
    };
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let id = app.account_ui.add_managed_fixture(Provider::Codex, 1167);
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", app.account_ui.now_ms);
    snapshot.detail = None;
    snapshot.windows = vec![UsageWindow {
        key: "session".into(),
        kind: account::WindowKind::Session,
        label: "Session".into(),
        used: 0.4,
        resets_at: None,
        span_secs: None,
        binding: false,
    }];
    // Exercise accepted probe completions; no returned background Task is polled.
    let probe = |app: &mut crate::app::Cagents, id: &AccountId, outcome| {
        let now = app.account_ui.now_ms;
        let ticket = app.account_ui.begin_probe_for_test(id, Trigger::Focus, now);
        drop(app.update(Message::AccountUi(Action::ProbeFinished(
            ticket.answered(outcome, false),
        ))));
    };
    app.account_ui.now_ms = snapshot.observed_at;
    probe(
        &mut app,
        &id,
        Outcome::Answered {
            identity: None,
            catalog: None,
            snapshot: Box::new(snapshot.clone()),
        },
    );
    let widths = [1_400.0, 1_100.0, 520.0, 360.0];
    for mode in AccountUsageDisplay::ALL {
        app.settings.account_usage_display = mode;
        for width in widths {
            let (texts, _, _) = measure(&app, &id, width);
            let (expected, opposite) = match mode {
                AccountUsageDisplay::Left => ("60%", "40% used"),
                AccountUsageDisplay::Used => ("40% used", "60%"),
            };
            assert!(texts.iter().any(|(text, _)| text == expected));
            assert!(!texts.iter().any(|(text, _)| text == opposite));
        }
    }
    app.settings.account_usage_display = AccountUsageDisplay::Left;
    let healthy = widths.map(|width| measure(&app, &id, width));
    // A healthy account, checked lately, is the usual case: no badge
    // says so.
    assert!(healthy.iter().all(|(texts, _, _)| {
        texts.iter().any(|(text, _)| text == "60%")
            && !texts.iter().any(|(text, _)| text == "Available")
            && !texts
                .iter()
                .any(|(text, _)| text.starts_with("Check failed:"))
    }));
    let failure = "Codex did not answer within 30 seconds";
    probe(&mut app, &id, Outcome::Failed(failure.into()));
    app.account_ui.now_ms = snapshot.observed_at + 2 * 60 * 60 * 1_000;
    assert_eq!(
        app.account_ui
            .account(&id)
            .unwrap()
            .usage()
            .snapshot
            .as_ref(),
        Some(&snapshot)
    );
    let caption =
        "Check failed: Codex did not answer within 30 seconds · showing figures from 2 hours ago";
    let mut wide_caption_height = None;
    for (index, width) in widths.into_iter().enumerate() {
        let (texts, size, controls) = measure(&app, &id, width);
        assert_eq!(
            controls, healthy[index].2,
            "existing controls stay in child zero"
        );
        assert!(texts.iter().any(|(text, _)| text == "60%"));
        assert!(!texts.iter().any(|(text, _)| text == "Available"));
        assert!(!texts.iter().any(|(text, _)| text == "Check failed"));
        let matches = texts
            .iter()
            .filter(|(text, _)| text == caption)
            .collect::<Vec<_>>();
        assert_eq!(
            matches.len(),
            1,
            "reason must be rendered, not tooltip-only: {width}"
        );
        let bounds = matches[0].1;
        assert!(bounds.width.is_finite() && bounds.height.is_finite());
        assert!(bounds.width > 0.0 && bounds.height > 0.0);
        assert!(bounds.y >= controls.y + controls.height);
        assert!(bounds.x >= 0.0 && bounds.x + bounds.width <= size.width + 0.1);
        assert!(bounds.y + bounds.height <= size.height + 0.1);
        assert!(size.height > healthy[index].1.height);
        // With figures in their place, the reason beside them is where a
        // failed check offers to ask again.
        assert!(
            texts.iter().any(|(text, _)| text == "Try again"),
            "{width}: {texts:?}"
        );
        if index == 0 {
            wide_caption_height = Some(bounds.height);
        }
        if width == 360.0 {
            assert!(
                bounds.height > wide_caption_height.unwrap(),
                "narrow reason wraps"
            );
        }
    }
    app.account_ui.now_ms = snapshot.observed_at;
    probe(
        &mut app,
        &id,
        Outcome::Answered {
            identity: None,
            catalog: None,
            snapshot: Box::new(snapshot.clone()),
        },
    );
    assert_eq!(
        app.account_ui
            .account(&id)
            .unwrap()
            .usage()
            .snapshot
            .as_ref(),
        Some(&snapshot)
    );
    for (index, width) in widths.into_iter().enumerate() {
        let (texts, size, controls) = measure(&app, &id, width);
        assert_eq!((size, controls), (healthy[index].1, healthy[index].2));
        assert!(texts.iter().any(|(text, _)| text == "60%"));
        assert!(
            !texts
                .iter()
                .any(|(text, _)| text.starts_with("Check failed:"))
        );
        assert!(!texts.iter().any(|(text, _)| text == "Check failed"));
        assert!(!texts.iter().any(|(text, _)| text == "Available"));
        // Current figures keep themselves so: nothing offers a check or
        // says how old they are.
        assert!(!texts.iter().any(|(text, _)| text == "Try again"));
        assert!(
            !texts.iter().any(|(text, _)| text.contains("Updated ")),
            "{width}: {texts:?}"
        );
    }
    // Long transport diagnostics cannot turn the visible row into an
    // unbounded body. Unicode stays intact, and what the figures are is
    // outside the cap.
    let long_failure = "界🙂é ".repeat(4_000);
    probe(&mut app, &id, Outcome::Failed(long_failure.clone().into()));
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(state.usage().failure.as_ref(), Some(&long_failure));
    assert_eq!(state.usage().snapshot.as_ref(), Some(&snapshot));
    // The caption's tooltip carries the whole failure.
    let expected = format!(
        "Check failed: {}… · showing figures from just now",
        "界🙂é ".repeat(30).trim_end(),
    );
    let (texts, size, controls) = measure(&app, &id, 360.0);
    let captions = texts
        .iter()
        .filter(|(text, _)| text.starts_with("Check failed:"))
        .collect::<Vec<_>>();
    assert_eq!(captions.len(), 1);
    assert_eq!(captions[0].0, expected);
    assert!(captions[0].0.chars().count() < 180);
    assert!(captions[0].1.height.is_finite() && captions[0].1.height > 0.0);
    assert!(captions[0].1.x + captions[0].1.width <= size.width + 0.1);
    assert!(captions[0].1.y + captions[0].1.height <= size.height + 0.1);
    assert_eq!(controls, healthy[3].2);
    // Existing sentence punctuation is not duplicated by the caption.
    probe(
        &mut app,
        &id,
        Outcome::Failed("Codex could not read usage just now.".into()),
    );
    let (texts, _, _) = measure(&app, &id, 520.0);
    assert!(
        texts
            .iter()
            .any(|(text, _)| text == "Couldn't check usage · showing figures from just now")
    );
    // A first failed check explains the failure without claiming cached figures.
    let unchecked = app.account_ui.add_managed_fixture(Provider::Codex, 1168);
    probe(&mut app, &unchecked, Outcome::Failed(failure.into()));
    let (texts, _, _) = measure(&app, &unchecked, 360.0);
    assert!(
        texts
            .iter()
            .any(|(text, _)| text == "Codex did not answer within 30 seconds")
    );
    assert!(
        !texts
            .iter()
            .any(|(text, _)| text.contains("showing figures") || text.contains("last figures"))
    );
}

fn rendered_texts(mut element: Element<'_, Message>, width: f32) -> Vec<String> {
    use iced::advanced::{
        Layout as WidgetLayout, layout,
        widget::{Operation, Tree},
    };

    #[derive(Default)]
    struct Texts(Vec<String>);
    impl Operation for Texts {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
            self.0.push(text.to_owned());
        }
    }
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 900.0)),
    );
    let mut texts = Texts::default();
    element
        .as_widget_mut()
        .operate(&mut tree, WidgetLayout::new(&node), &renderer, &mut texts);
    texts.0
}

fn row_texts(app: &Cagents, id: &AccountId, width: f32) -> Vec<String> {
    let state = &app.account_ui;
    let account = state.account(id).unwrap();
    let layout = layout_of(width, &shown_columns(state, &[account.account.provider]));
    rendered_texts(row(app, account, &layout, None, None, None), room(width))
}

#[test]
fn the_header_is_a_title_and_a_project_s_account_says_so_in_its_row() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let id = app.account_ui.add_managed_fixture(Provider::Claude, 201);
    let project = (
        crate::model::ProjectId::new(),
        "Fixture",
        Path::new("/fixture"),
    );
    let state = &app.account_ui;
    let (_, layout) = table_layout(state, 900.0);
    let texts = rendered_texts(toolbar(state, &layout), room(900.0));
    assert_eq!(
        texts.first().map(String::as_str),
        Some("Accounts"),
        "{texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("Fixture")
            || text.contains("Compare usage")
            || text.contains("Use for this project")),
        "{texts:?}"
    );
    let row_texts = |app: &Cagents| {
        let state = &app.account_ui;
        let (_, layout) = table_layout(state, 900.0);
        rendered_texts(
            row(
                app,
                state.account(&id).unwrap(),
                &layout,
                Some(project),
                None,
                None,
            ),
            room(900.0),
        )
    };
    assert!(!row_texts(&app).contains(&"Fixture".to_owned()));
    let mut registry = app.account_ui.registry.clone();
    registry.set_project_default(
        Path::new("/fixture"),
        &app.account_ui.account(&id).unwrap().account,
    );
    app.account_ui.set_registry(registry);
    let texts = row_texts(&app);
    assert!(texts.contains(&"Fixture".to_owned()), "{texts:?}");
}

#[test]
fn default_account_menus_describe_shell_binding_only_when_supported() {
    let project = (
        crate::model::ProjectId::new(),
        "Fixture",
        Path::new("/fixture"),
    );
    for (provider, shells) in [(Provider::Claude, true), (Provider::Antigravity, false)] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(provider, 201);
        let account = app.account_ui.account(&id).unwrap();
        let texts = rendered_texts(menu(&app, account, Some(project), None), 320.0);
        let has = |label: &str| texts.iter().any(|text| text == label);
        assert!(has("Use for new chats"), "{texts:?}");
        assert!(has("Use for Fixture only"), "{texts:?}");
        assert_eq!(has("And for new shell terminals"), shells, "{texts:?}");
        assert!(
            has(if shells {
                "New chats and shells in every worktree of this project"
            } else {
                "New chats in every worktree of this project"
            }),
            "{texts:?}"
        );
    }
}

#[test]
fn an_antigravity_row_shows_each_model_pool_or_why_it_has_none() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let id = app
        .account_ui
        .add_managed_fixture(Provider::Antigravity, 3906);
    let now = app.account_ui.now_ms;
    let now_seconds = unix_seconds(now);
    let pooled = |pool: &str, period: &str, used: f32, reset_in: i64| UsageWindow {
        key: format!("agy:{pool}:{period}"),
        kind: account::WindowKind::Scoped,
        label: format!("{pool} · {period}"),
        used,
        resets_at: Some(now_seconds + reset_in),
        span_secs: Some(if period == "Weekly" {
            7 * 86_400
        } else {
            5 * 3_600
        }),
        binding: false,
    };
    let answer = |app: &mut crate::app::Cagents, snapshot: UsageSnapshot| {
        let now = app.account_ui.now_ms;
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now);
        drop(
            app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
                Outcome::Answered {
                    identity: None,
                    catalog: None,
                    snapshot: Box::new(snapshot),
                },
                false,
            )))),
        );
    };
    let mut snapshot = UsageSnapshot::state(UsageStatus::Warning, "", now);
    snapshot.detail = None;
    snapshot.windows = vec![
        pooled("Gemini Models", "5-hour", 0.35, 2 * 3600),
        pooled("Gemini Models", "Weekly", 0.19, 4 * 86_400),
        pooled("Claude and GPT models", "5-hour", 0.86, 3 * 3600),
        pooled("Claude and GPT models", "Weekly", 0.58, 5 * 86_400),
    ];
    answer(&mut app, snapshot);
    for width in [1_400.0, 520.0, 360.0] {
        let texts = row_texts(&app, &id, width);
        // Each pool under its own name, with its session and week.
        for text in [
            "Gemini Models",
            "Claude and GPT models",
            "65%",
            "81%",
            "14%",
            "42%",
        ] {
            assert!(
                texts.iter().any(|shown| shown == text),
                "{width}: {texts:?}"
            );
        }
        assert!(
            !texts
                .iter()
                .any(|shown| shown == "Not reported" || shown == "Model weekly"),
            "{width}: {texts:?}"
        );
    }

    let reason = "Antigravity took too long to report its usage limits.";
    answer(
        &mut app,
        UsageSnapshot::state(UsageStatus::Ok, reason, now + 1),
    );
    for width in [1_400.0, 520.0, 360.0] {
        let texts = row_texts(&app, &id, width);
        assert!(
            texts.iter().any(|shown| shown == "Usage unavailable"),
            "{width}: {texts:?}"
        );
        // The reason is the state's tooltip, and what a screen reader
        // hears with it.
        let state = &app.account_ui;
        let layout = layout_of(width, &shown_columns(state, &[Provider::Antigravity]));
        let spoken = accessible(
            row(&app, state.account(&id).unwrap(), &layout, None, None, None),
            iced::Size::new(width, 400.0),
        );
        assert!(
            spoken
                .iter()
                .any(|(label, _, _)| *label == format!("Usage unavailable. {reason}")),
            "{width}: {spoken:?}"
        );
    }
    // Signed in all the same, so it can still be used: nothing marks it
    // as anything but the usual.
    let wide = row_texts(&app, &id, 1_400.0);
    assert!(
        !wide
            .iter()
            .any(|shown| shown == "Signed out" || shown == "Check failed"),
        "{wide:?}"
    );
}

#[test]
fn a_missing_cli_is_explained_once_for_the_group_with_its_remedy() {
    use iced::advanced::{
        Layout as WidgetLayout, layout,
        widget::{Operation, Tree},
    };

    #[derive(Default)]
    struct Texts(Vec<String>);
    impl Operation for Texts {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
            self.0.push(text.to_owned());
        }
    }
    let renderer = crate::app::tests::headless_renderer();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let first = app.account_ui.add_managed_fixture(Provider::Codex, 1168);
    let second = app.account_ui.add_managed_fixture(Provider::Codex, 1169);
    app.account_ui.installed.insert(Provider::Codex, false);
    for id in [&first, &second] {
        app.account_ui
            .account_mut(id)
            .unwrap()
            .usage_for_test()
            .failure = Some("Codex is not installed".into());
    }
    let width = 1_100.0;
    let mut element = group(&app, Provider::Codex, &layout(width), None);
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 2_000.0)),
    );
    let mut texts = Texts::default();
    element
        .as_widget_mut()
        .operate(&mut tree, WidgetLayout::new(&node), &renderer, &mut texts);
    let texts = texts.0;
    let count = |wanted: &str| texts.iter().filter(|text| text.as_str() == wanted).count();
    assert_eq!(
        count(
            "Codex isn't installed on this computer. Install runs its maker's own command in a terminal."
        ),
        1
    );
    assert_eq!(count("Install Codex"), 1);
    assert!(
        !texts.iter().any(|text| text.starts_with("Check failed:")),
        "rows do not repeat the group's explanation: {texts:?}"
    );
}

/// A device whose cagents predates a provider can't run it whatever is
/// installed there, so its window names the cagents, in Accounts and in a
/// chat's notice, and offers no installation that wouldn't help.
#[test]
fn a_provider_a_devices_cagents_predates_asks_for_a_newer_cagents() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_PREDATES_PROVIDER";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!(
                    "{module}::a_provider_a_devices_cagents_predates_asks_for_a_newer_cagents"
                ),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", directory.path())
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .env("XDG_STATE_HOME", directory.path().join("state"))
            .env("XDG_CACHE_HOME", directory.path().join("cache"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use crate::new_agents::{Standing, Unavailable};

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let configuration = crate::device::configuration_path().unwrap();
    std::fs::create_dir_all(configuration.parent().unwrap()).unwrap();
    std::fs::write(
        configuration,
        br#"{"devices":[{"name":"laptop","host":"fixture.invalid"}]}"#,
    )
    .unwrap();
    // Selection is configuration-only: no SSH is started.
    crate::device::select(Some("laptop")).unwrap();
    let read = |app: &mut Cagents, installed| {
        let generation = app.account_ui.discovery_generation;
        drop(app.update(Message::AccountUi(Action::RemoteLoaded(
            generation,
            Ok(Box::new(
                crate::app::account_ui::app_tests::accounts_snapshot(
                    Registry::default(),
                    installed,
                ),
            )),
        ))));
    };
    let mut listed: std::collections::BTreeMap<_, _> = Provider::ALL
        .into_iter()
        .map(|provider| (provider, true))
        .collect();
    listed.remove(&Provider::Vibe);
    read(&mut app, listed.clone());
    assert_eq!(
        app.account_ui.standing(Provider::Vibe),
        Standing::Unavailable(Unavailable::Unsupported)
    );
    assert_eq!(
        app.account_ui.provider_settings_status(Provider::Vibe),
        "Mistral Vibe needs a newer cagents on laptop"
    );
    assert_eq!(
        app.missing_provider_note(Provider::Vibe, true, false),
        "Mistral Vibe needs a newer cagents on laptop. Update cagents there, or choose another model."
    );
    let texts = rendered_texts(group(&app, Provider::Vibe, &layout(1_100.0), None), 1_100.0);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("needs a newer cagents on laptop")),
        "{texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("Install")),
        "{texts:?}"
    );

    // Updated, it says whether the CLI is there like any other.
    listed.insert(Provider::Vibe, false);
    read(&mut app, listed);
    assert_eq!(
        app.account_ui.standing(Provider::Vibe),
        Standing::Unavailable(Unavailable::NotInstalled)
    );
    let texts = rendered_texts(group(&app, Provider::Vibe, &layout(1_100.0), None), 1_100.0);
    assert!(
        texts.iter().any(|text| text.starts_with("Install")),
        "{texts:?}"
    );
}

/// A window with a linked Codex home, whose menu can offer to forget it,
/// and the directory holding the home.
pub(in crate::app) fn linked_home(app: &mut Cagents) -> (AccountId, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("linked");
    std::fs::create_dir(&home).unwrap();
    let key = uuid::Uuid::new_v4();
    let mut registry = app.account_ui.registry.clone();
    registry
        .link(
            Provider::Codex,
            key,
            home.clone(),
            None,
            app.account_ui.homes.as_ref(),
            1,
        )
        .unwrap();
    app.account_ui.set_registry(registry);
    (Account::linked(Provider::Codex, key, home).id(), directory)
}

/// The menu of the account a question is asked about, while one is.
pub(in crate::app) fn asking_menu(app: &Cagents) -> Option<Element<'_, Message>> {
    let table = &app.account_ui.table;
    let id = table
        .confirm_remove
        .as_ref()
        .or(table.confirm_shared.as_ref())?;
    Some(menu(app, app.account_ui.account(id)?, None, None))
}

/// The account whose menu is open, asking or not.
pub(in crate::app) fn menu_account(app: &Cagents) -> Option<AccountId> {
    app.account_ui.table.menu.clone()
}

/// The account menu that is open, asking or not.
pub(in crate::app) fn open_menu(app: &Cagents) -> Option<Element<'_, Message>> {
    let id = app.account_ui.table.menu.as_ref()?;
    Some(menu(app, app.account_ui.account(id)?, None, None))
}

/// Escape in an open account menu, as the window delivers it: first to
/// the menu's surface, whose messages are handled before the window's
/// key subscription hears the same key, captured. `focus` focuses the
/// rendered control with that id first.
fn escape_through_the_menu(app: &mut Cagents, account: &AccountId, focus: Option<widget::Id>) {
    use iced::advanced::{clipboard, widget::operation};
    use iced::runtime::{UserInterface, user_interface::Cache};
    use iced::{Event, Point, Size, mouse};

    let mut renderer = crate::app::tests::headless_renderer();
    let messages = {
        let state = app.account_ui.account(account).unwrap();
        let element = actions(app, state, None, None);
        let mut ui = UserInterface::build(
            element,
            Size::new(700.0, 600.0),
            Cache::new(),
            &mut renderer,
        );
        if let Some(focus) = focus {
            ui.operate(&renderer, &mut operation::focusable::focus(focus));
        }
        let mut messages = Vec::new();
        let _ = ui.update(
            &[Event::Keyboard(crate::app::dialog_ui::tests::key_press(
                keyboard::key::Named::Escape,
            ))],
            mouse::Cursor::Available(Point::new(690.0, 590.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        messages
    };
    assert!(!messages.is_empty(), "the menu's surface answers Escape");
    for message in messages {
        drop(app.update(message));
    }
    drop(app.update(Message::KeyEvent {
        event: crate::app::dialog_ui::tests::key_press(keyboard::key::Named::Escape),
        captured: true,
    }));
}

/// Each of the pane's menus opens with the keyboard on its first item, and
/// closing one moves it nowhere new.
#[test]
fn the_account_menus_take_the_keyboard() {
    use crate::ui_controls::accessibility_probe::keyboard_enters;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (account, _home) = linked_home(&mut app);
    let provider = app.account_ui.account(&account).unwrap().account.provider;
    for (name, open, close) in [
        (
            "account",
            Action::Menu(Some(account.clone())),
            Action::Menu(Some(account)),
        ),
        ("add", Action::AddMenu(true), Action::AddMenu(false)),
        (
            "provider",
            Action::ProviderMenu(Some(provider)),
            Action::ProviderMenu(None),
        ),
    ] {
        let task = app.update_account_ui(open);
        assert!(
            keyboard_enters(table(&app, 1_100.0), task, &open_menu_id()),
            "{name}"
        );
        let task = app.update_account_ui(close);
        assert!(
            !keyboard_enters(table(&app, 1_100.0), task, &open_menu_id()),
            "{name} closed"
        );
        assert!(!app.account_ui.table.has_popup(), "{name} closed");
    }
}

/// One Escape answers one thing. In a menu asking whether to forget a
/// home, it withdraws the question and leaves the menu open; in a menu
/// open over a rename, it closes the menu and leaves the rename.
#[test]
fn one_escape_in_an_account_menu_answers_only_the_innermost_thing() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (account, _home) = linked_home(&mut app);
    drop(app.update(Message::AccountUi(Action::Menu(Some(account.clone())))));
    drop(app.update(Message::AccountUi(Action::Remove(account.clone()))));
    assert!(app.account_menu_asks().is_some());
    escape_through_the_menu(&mut app, &account, Some(forget_cancel_id(&account)));
    assert!(
        app.account_menu_asks().is_none(),
        "the question is withdrawn"
    );
    assert_eq!(
        app.account_ui.table.menu.as_ref(),
        Some(&account),
        "its menu stays open"
    );

    app.account_ui.table.rename = Some((account.clone(), "Work".into()));
    escape_through_the_menu(&mut app, &account, None);
    assert_eq!(app.account_ui.table.menu, None, "the menu closes");
    assert!(
        app.account_ui.table.rename.is_some(),
        "and the rename beneath it carries on"
    );
    assert!(!app.input_focus.escape_answered, "the key is spent once");
}

#[test]
fn removal_menus_say_what_stays_and_send_the_confirmation() {
    use iced::advanced::{clipboard, widget::Operation};
    use iced::runtime::{UserInterface, user_interface::Cache};
    use iced::{Event, Point, Rectangle, Size, mouse};

    #[derive(Default)]
    struct Texts(Vec<(String, Rectangle)>);
    impl Operation for Texts {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: Rectangle, text: &str) {
            self.0.push((text.into(), bounds));
        }
    }
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let managed = app.account_ui.add_managed_fixture(Provider::Codex, 1087);
    let directory = tempfile::tempdir().unwrap();
    let linked_home = directory.path().join("linked");
    std::fs::create_dir(&linked_home).unwrap();
    let linked_key = uuid::Uuid::new_v4();
    let mut registry = app.account_ui.registry.clone();
    registry
        .link(
            Provider::Codex,
            linked_key,
            linked_home.clone(),
            None,
            app.account_ui.homes.as_ref(),
            1,
        )
        .unwrap();
    app.account_ui.set_registry(registry);
    let linked = Account::linked(Provider::Codex, linked_key, linked_home).id();
    let mut renderer = crate::app::tests::headless_renderer();
    for width in [700.0, 320.0] {
        let gone = Account::linked(Provider::Codex, uuid::Uuid::new_v4(), "/gone".into()).id();
        for (id, forget, chats, copy_to, enabled) in [
            // Removing one waits until its chats are counted.
            (&managed, false, SavedChats::Counting, None, false),
            (&managed, false, SavedChats::Counted(12), None, true),
            (
                &managed,
                false,
                SavedChats::Counted(12),
                Some(&linked),
                true,
            ),
            // Its chats aren't left behind because their new place is gone.
            (&managed, false, SavedChats::Counted(12), Some(&gone), false),
            (&linked, true, SavedChats::Counted(12), None, true),
        ] {
            let id = id.clone();
            app.account_ui.table.confirm_chats = chats;
            app.account_ui.table.confirm_copy_to = copy_to.cloned();
            app.account_ui.table.forget_missing(|id| *id != gone);
            app.account_ui.table.confirm_remove = Some(id.clone());
            app.account_ui.table.confirm_in_use = 1;
            let account = app.account_ui.account(&id).unwrap();
            let element = menu(&app, account, None, None);
            let mut ui = UserInterface::build(
                element,
                Size::new(width, 600.0),
                Cache::new(),
                &mut renderer,
            );
            let mut texts = Texts::default();
            ui.operate(&renderer, &mut texts);
            let button = if forget {
                "Forget home"
            } else {
                "Remove account"
            };
            assert!(
                !texts
                    .0
                    .iter()
                    .any(|(text, _)| text.contains("Resuming saved chats will require"))
            );
            let caption = if forget {
                "This only removes the home from cagents. Its login, sessions and files stay where they are."
            } else {
                "It is signed out and moves to Archived. Its files stay on this computer, where you can restore it and sign in again."
            };
            let bounds = texts
                .0
                .iter()
                .find(|(text, _)| text == caption)
                .expect("visible truthful caption")
                .1;
            assert!(bounds.width > 0.0 && bounds.height > 0.0 && bounds.height.is_finite());
            assert!(bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.1);
            assert!(bounds.y + bounds.height < 600.0);
            let target = texts
                .0
                .iter()
                .find(|(text, _)| text == button)
                .expect("button label")
                .1;
            let point = Point::new(target.center_x(), target.center_y());
            let mut messages = Vec::new();
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::CursorMoved { position: point }),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ],
                mouse::Cursor::Available(point),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            if enabled {
                assert!(
                    matches!(messages.as_slice(), [Message::AccountUi(Action::RemoveConfirm(received))] if *received == id)
                );
            } else {
                assert!(
                    messages.is_empty(),
                    "nothing is removed before it is settled where its chats go"
                );
            }
        }
    }
}

#[test]
fn removal_menu_warns_for_default_account_and_shows_plan_failure_reason() {
    use iced::advanced::widget::Operation;
    use iced::runtime::{UserInterface, user_interface::Cache};
    use iced::{Rectangle, Size};

    #[derive(Default)]
    struct Texts(Vec<String>);
    impl Operation for Texts {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, _: Rectangle, text: &str) {
            self.0.push(text.into());
        }
    }

    let collect =
        |app: &Cagents, id: &AccountId, project: Option<(crate::model::ProjectId, &str, &Path)>| {
            let mut renderer = crate::app::tests::headless_renderer();
            let account = app.account_ui.account(id).unwrap();
            let element = menu(app, account, project, None);
            let mut ui = UserInterface::build(
                element,
                Size::new(500.0, 600.0),
                Cache::new(),
                &mut renderer,
            );
            let mut texts = Texts::default();
            ui.operate(&renderer, &mut texts);
            texts.0
        };

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let managed = app.account_ui.add_managed_fixture(Provider::Codex, 1091);
    let managed_account = app.account_ui.account(&managed).unwrap().account.clone();
    app.choose_accounts_for_test(|registry| {
        registry.set_default(&managed_account);
        registry.set_project_default(Path::new("/work/cagents"), &managed_account);
    });
    app.account_ui.table.confirm_remove = Some(managed.clone());
    app.account_ui.table.confirm_chats =
        SavedChats::Unavailable("An account history entry is a symbolic link.".into());

    let project = Some((
        crate::model::ProjectId::new(),
        "cagents",
        Path::new("/work/cagents"),
    ));
    let texts = collect(&app, &managed, project);
    assert!(
        texts.iter().any(|text| {
            text.starts_with(
                "New Codex chats use this account, and cagents is set to it. They will use ",
            )
        }),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|text| {
            text == "Its saved chats couldn't be counted: An account history entry is a symbolic link. They stay with it."
        }),
        "{texts:?}"
    );

    // Adding a second alternative switches the fallback wording to automatic selection.
    let _second = app.account_ui.add_managed_fixture(Provider::Codex, 1092);
    let texts = collect(&app, &managed, None);
    assert!(
        texts.iter().any(|text| {
            text == "New Codex chats use this account, and 1 project is set to it. They will go back to Auto, which picks one of your other accounts."
        }),
        "{texts:?}"
    );
}
#[test]
fn a_reported_plan_stays_in_the_subtitle_without_moving_usage_or_actions() {
    let session_of = |reported: &str, width: f32| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let now = 1_790_000_000_000;
        app.account_ui.now_ms = now;
        let id = Account::system(Provider::Claude).id();
        let account = app.account_ui.account_mut(&id).unwrap();
        account.usage_for_test().present = true;
        let mut snapshot = UsageSnapshot::state(UsageStatus::Warning, "", now);
        snapshot.plan = Some("max".into());
        snapshot.plan_display_name = Some(reported.into());
        snapshot.rate_limit_tier = Some("fixture-rate-tier_999x".into());
        snapshot.windows = vec![UsageWindow {
            key: "session".into(),
            kind: account::WindowKind::Session,
            label: "Session".into(),
            used: 0.82,
            resets_at: None,
            span_secs: None,
            binding: false,
        }];
        account.usage_for_test().snapshot = Some(snapshot);
        assert_eq!(
            account.plan().as_deref(),
            Some(reported),
            "reported casing and punctuation are not reformatted"
        );
        let size = iced::Size::new(width, 600.0);
        let nodes = accessible(table(&app, width), size);
        let bounds = |label: &str| {
            nodes
                .iter()
                .find(|(name, _, _)| name == label)
                .map(|(_, bounds, _)| *bounds)
        };
        // The provider warns of this session, which says it is low.
        let session =
            bounds("5-hour: 18% left. Running low").expect("5-hour usage remains readable");
        // The menu is the row's one control: usage keeps itself current.
        assert!(bounds("Check now").is_none(), "{reported} {width}");
        {
            let account = app.account_ui.account(&id).unwrap();
            let label = &format!("Actions for {}", app.account_ui.display_name(account));
            let target = bounds(label).expect("essential action remains accessible");
            assert_eq!(target.width, design::COMPACT_CONTROL_SIZE);
            assert_eq!(target.height, design::COMPACT_CONTROL_SIZE);
            if target.y < session.y + session.height && session.y < target.y + target.height {
                assert!(target.x >= session.x + session.width, "{reported} {width}");
            }
            assert!(target.x + target.width <= width && target.y + target.height <= size.height);
            let messages = press(table(&app, width), size, label);
            assert!(
                matches!(messages.as_slice(), [Message::AccountUi(Action::Menu(Some(account)))] if account == &id)
            );
        }
        session
    };
    for width in [360.0, 520.0, 800.0, 920.0, 1_200.0] {
        let baseline = session_of("Ultra", width);
        for reported in [
            "Max 5x",
            "Max 20x",
            "Fixture Horizon",
            "mAX / EDU · Preview!",
            "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX",
        ] {
            assert_eq!(
                session_of(reported, width),
                baseline,
                "reported plan {reported:?} must not shift usage at {width}"
            );
        }
    }
}

/// What the status bar's accounts list says new chats start on, by its
/// control, which is named for the agent after the label drawn beside it.
fn new_chats_start_on(app: &Cagents) -> Option<String> {
    use iced::advanced::mouse;
    use iced::runtime::{UserInterface, user_interface::Cache};

    let mut renderer = crate::app::tests::headless_renderer();
    let ui = UserInterface::build(
        app.account_popover_content(),
        iced::Size::new(420.0, 900.0),
        Cache::new(),
        &mut renderer,
    );
    let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
    tree.root()
        .iter()
        .chain(tree.children())
        .map(|node| node.node())
        .find(|node| {
            node.label()
                .is_some_and(|label| label.starts_with("New chats start on, "))
        })
        .and_then(|node| node.value().map(str::to_owned))
}

/// What `element`, laid out in `size`, names for a screen reader: each
/// node's label, bounds and whether it can be used.
fn accessible(
    element: Element<'_, Message>,
    size: iced::Size,
) -> Vec<(String, iced::Rectangle, bool)> {
    use iced::advanced::mouse;
    use iced::runtime::{UserInterface, user_interface::Cache};

    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(element, size, Cache::new(), &mut renderer);
    ui.draw(
        &mut renderer,
        &cosmic::theme::active(),
        &iced::advanced::renderer::Style::default(),
        mouse::Cursor::Unavailable,
    );
    let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
    tree.root()
        .iter()
        .chain(tree.children())
        .filter_map(|node| {
            let node = node.node();
            let label = node.label()?.to_owned();
            let bounds = node.bounds()?;
            Some((
                label,
                iced::Rectangle {
                    x: bounds.x0 as f32,
                    y: bounds.y0 as f32,
                    width: (bounds.x1 - bounds.x0) as f32,
                    height: (bounds.y1 - bounds.y0) as f32,
                },
                !node.is_disabled(),
            ))
        })
        .fold(Vec::new(), |mut nodes, node| {
            // The tree's root lists some nodes among its children too.
            if !nodes.contains(&node) {
                nodes.push(node);
            }
            nodes
        })
}

/// The radio buttons `element`, laid out in `size`, offers a screen
/// reader: each one's name, whether it is checked, and what more it says.
fn radios(element: Element<'_, Message>, size: iced::Size) -> Vec<(String, bool, Option<String>)> {
    use iced::advanced::mouse;
    use iced::runtime::{UserInterface, user_interface::Cache};
    use iced_accessibility::accesskit::{Role, Toggled};

    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(element, size, Cache::new(), &mut renderer);
    ui.draw(
        &mut renderer,
        &cosmic::theme::active(),
        &iced::advanced::renderer::Style::default(),
        mouse::Cursor::Unavailable,
    );
    let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
    let mut found: Vec<(String, bool, Option<String>)> = Vec::new();
    for node in tree.root().iter().chain(tree.children()) {
        let node = node.node();
        if node.role() != Role::RadioButton {
            continue;
        }
        let radio = (
            node.label().unwrap_or_default().to_owned(),
            node.toggled() == Some(Toggled::True),
            node.description().map(str::to_owned),
        );
        if !found.contains(&radio) {
            found.push(radio);
        }
    }
    found
}

/// The messages a click on the control `element` names `label` sends.
fn press(element: Element<'_, Message>, size: iced::Size, label: &str) -> Vec<Message> {
    use iced::advanced::{clipboard, mouse};
    use iced::runtime::{UserInterface, user_interface::Cache};

    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(element, size, Cache::new(), &mut renderer);
    ui.draw(
        &mut renderer,
        &cosmic::theme::active(),
        &iced::advanced::renderer::Style::default(),
        mouse::Cursor::Unavailable,
    );
    let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
    let bounds = tree
        .root()
        .iter()
        .chain(tree.children())
        .find(|node| node.node().label() == Some(label))
        .and_then(|node| node.node().bounds())
        .unwrap_or_else(|| panic!("a control named {label:?}"));
    let point = iced::Point::new(
        ((bounds.x0 + bounds.x1) / 2.0) as f32,
        ((bounds.y0 + bounds.y1) / 2.0) as f32,
    );
    let mut messages = Vec::new();
    let _ = ui.update(
        &[
            iced::Event::Mouse(mouse::Event::CursorMoved { position: point }),
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
        mouse::Cursor::Available(point),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    messages
}

/// A row with no figures worth reading says why in their place, with
/// the way to put it right, and what failed beneath it.
#[test]
fn a_row_without_figures_says_why_and_offers_the_remedy() {
    let now = 10 * schedule::MANUAL_DEBOUNCE;
    let state = State {
        now_ms: now,
        ..State::default()
    };
    let mut account = account_with(Provider::Codex, 1, None);
    let id = account.id.clone();
    let problem_of = |account: &AccountState| problem(&state, account, now);

    let checking = problem_of(&account).expect("a first check is pending");
    assert_eq!(checking.text, "Checking…");
    assert!(checking.busy && checking.remedy.is_none());

    account.usage_for_test().failure = Some("Codex could not read usage just now.".into());
    let failed = problem_of(&account).unwrap();
    assert_eq!(failed.text, "Couldn't check usage");
    assert!(matches!(
        failed.remedy,
        Some(("Try again", Some(Message::AccountUi(Action::Refresh(ref retried))))) if *retried == id
    ));
    // The figures' place says that the check failed, which is all there is
    // to say until the provider gives a cause.
    assert_eq!(failure_caption(&account, now, true), None);
    account.usage_for_test().failure = Some("Codex did not answer within 30 seconds".into());
    assert_eq!(
        failure_caption(&account, now, true).unwrap(),
        "Codex did not answer within 30 seconds"
    );
    account.schedule_for_test().start(Trigger::Manual, now);
    let retrying = problem_of(&account).unwrap();
    assert_eq!(retrying.text, "Checking…");
    assert!(retrying.busy);
    assert_eq!(
        failure_caption(&account, now, true).unwrap(),
        "Check failed: Codex did not answer within 30 seconds"
    );
    // Beside something else, such as a sign-out, the line says it all.
    assert_eq!(
        failure_caption(&account, now, false).unwrap(),
        "Check failed: Codex did not answer within 30 seconds · checking again…"
    );
    account.schedule_for_test().fail(now + 1);

    // Signed out says so ahead of a failed check, and signs in again.
    account.usage_for_test().snapshot = Some(UsageSnapshot::state(
        UsageStatus::NeedsLogin,
        "Signed out",
        now,
    ));
    let signed_out = problem_of(&account).unwrap();
    assert_eq!(signed_out.text, "Signed out");
    assert!(matches!(
        signed_out.remedy,
        Some(("Sign in again", Some(Message::AccountUi(Action::SignIn(ref signed))))) if *signed == id
    ));

    // Figures are figures, even beside a failed check: the caption
    // beneath says how old the kept figures are.
    let resets_at = unix_seconds(now) + 3_600;
    let mut account = account_with(Provider::Codex, 1, Some((0.4, resets_at)));
    assert!(problem_of(&account).is_none());
    account.usage_for_test().failure = Some("Codex did not answer".into());
    assert!(problem_of(&account).is_none());
    let observed = account
        .usage_for_test()
        .snapshot
        .as_ref()
        .unwrap()
        .observed_at;
    assert_eq!(
        failure_caption(&account, observed, false).unwrap(),
        "Check failed: Codex did not answer · showing figures from just now"
    );
    assert_eq!(
        failure_caption(&account, observed + 2 * 60 * 60 * 1_000, false).unwrap(),
        "Check failed: Codex did not answer · showing figures from 2 hours ago"
    );
    let older = failure_caption(&account, observed + 10 * 24 * 60 * 60 * 1_000, false).unwrap();
    assert!(
        older.starts_with("Check failed: Codex did not answer · showing figures from ")
            && !older.contains("from on "),
        "{older}"
    );
    account
        .usage_for_test()
        .snapshot
        .as_mut()
        .unwrap()
        .observed_at = 0;
    assert_eq!(
        failure_caption(&account, now, false).unwrap(),
        "Check failed: Codex did not answer · showing the last figures"
    );

    // Out of usage says until when.
    let mut account = account_with(Provider::Codex, 1, Some((1.0, resets_at)));
    account.usage_for_test().snapshot.as_mut().unwrap().status = UsageStatus::Limited;
    let used_up = problem_of(&account).unwrap();
    assert!(
        used_up.text.starts_with("Out of usage until "),
        "{}",
        used_up.text
    );

    // One model's limit, though the provider marks it, doesn't hold the
    // account past its own.
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.windows.push(UsageWindow {
        key: "weekly_scoped:fable".into(),
        kind: account::WindowKind::Scoped,
        label: "Weekly · Fable".into(),
        used: 1.0,
        resets_at: Some(resets_at + 5 * 86_400),
        span_secs: None,
        binding: true,
    });
    assert_eq!(problem_of(&account).unwrap().text, used_up.text);

    // Out of two limits of its own, it is back once both have reset.
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    let weekly_resets_at = resets_at + 3 * 86_400;
    snapshot.windows.push(UsageWindow {
        key: "codex:secondary".into(),
        kind: account::WindowKind::Weekly,
        label: "Weekly".into(),
        used: 1.0,
        resets_at: Some(weekly_resets_at),
        span_secs: None,
        binding: false,
    });
    assert_eq!(
        problem_of(&account).unwrap().text,
        format!(
            "Out of usage until {}",
            account::format_local_moment(weekly_resets_at, unix_seconds(now))
        )
    );
}

/// An account that runs on a key says so where its figures would be, and
/// where to change that if it has a plan to go back to.
#[test]
fn a_row_on_a_key_names_the_setting_and_its_file() {
    let state = State::default();
    let now = 1_000;
    let mut account = account_with(Provider::Claude, 1, Some((0.4, 500)));
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.plan = Some("max".into());
    snapshot.charge_to_setting("ANTHROPIC_API_KEY");
    let on_key = problem(&state, &account, now).unwrap();
    assert_eq!(on_key.text, "Uses an API key");
    assert_eq!(
        on_key.tip.as_deref().unwrap(),
        "This account's settings.json sets ANTHROPIC_API_KEY, so Claude uses that instead of the plan you signed in to. To use the plan, remove it from /accounts/1/settings.json."
    );
    assert!(on_key.remedy.is_none() && !on_key.busy);

    // The only sign-in isn't called a mistake.
    let mut account = account_with(Provider::Claude, 1, Some((0.4, 500)));
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.charge_to_setting("apiKeyHelper");
    let on_key = problem(&state, &account, now).unwrap();
    assert_eq!(on_key.text, "Uses an API key");
    assert_eq!(
        on_key.tip.unwrap(),
        "Claude uses apiKeyHelper from /accounts/1/settings.json."
    );

    // One cagents was started with isn't blamed on the file.
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.charge_to_setting("ANTHROPIC_API_KEY");
    snapshot.shell_key = Some(Default::default());
    assert_eq!(
        problem(&state, &account, now).unwrap().tip.as_deref(),
        Some("Claude uses ANTHROPIC_API_KEY from where cagents was started.")
    );

    // The account's own key beside one of the shell's is still its own, also
    // where it goes to the shell's address.
    let own_key = |account: &mut AccountState, route: Option<&str>| {
        let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
        snapshot.shell_key = Some(account::ShellKey {
            route: route.map(str::to_owned),
            own_key: true,
            ..Default::default()
        });
        problem(&state, account, now).unwrap().tip.unwrap()
    };
    let tip = own_key(&mut account, None);
    assert_eq!(
        tip,
        "Claude uses ANTHROPIC_API_KEY from /accounts/1/settings.json."
    );
    let tip = own_key(&mut account, Some("ANTHROPIC_BASE_URL"));
    assert!(
        tip.contains("with ANTHROPIC_API_KEY from /accounts/1/settings.json"),
        "{tip}"
    );

    // A route is named with what goes to it.
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.shell_key.as_mut().unwrap().own_key = false;
    let routed = problem(&state, &account, now).unwrap();
    assert_eq!(routed.text, "Uses another address");
    let tip = routed.tip.unwrap();
    assert!(
        tip.starts_with("ANTHROPIC_BASE_URL and ANTHROPIC_API_KEY are set where cagents"),
        "{tip}"
    );
    let cloud = "CLAUDE_CODE_USE_BEDROCK";
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.charge_to_setting(cloud);
    snapshot.shell_key = Some(account::ShellKey {
        route: Some(cloud.into()),
        ..Default::default()
    });
    let routed = problem(&state, &account, now).unwrap();
    assert_eq!(routed.text, "Uses a cloud provider");
    assert!(routed.tip.unwrap().contains("which bills it"));
}

/// An address from the environment leaves the figures of the login there, and
/// the row says that they may not be what its chats use.
#[test]
fn an_address_from_the_environment_is_told_beside_the_figures() {
    let state = State::default();
    let mut account = account_with(Provider::Claude, 1, Some((0.4, 500)));
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.key_setting = Some("ANTHROPIC_BASE_URL".into());
    snapshot.shell_key = Some(account::ShellKey {
        route: Some("ANTHROPIC_BASE_URL".into()),
        ..Default::default()
    });
    assert!(snapshot.payer_unknown());
    assert!(
        problem(&state, &account, 1_000).is_none(),
        "keeps its figures"
    );
    let tip = key_setting_tip(&state, &account, "ANTHROPIC_BASE_URL");
    assert!(tip.contains("set where cagents was started"), "{tip}");
    assert!(tip.contains("may not be what pays"), "{tip}");
    assert!(!tip.contains("settings.json"), "{tip}");
}

/// An added account keeps its own sign-in and its figures. Its row says which
/// gateway from the environment isn't used there, and how to use it.
#[test]
fn a_row_says_that_an_added_account_goes_without_the_shells_gateway() {
    let state = State::default();
    let mut account = account_with(Provider::Claude, 1, Some((0.4, 500)));
    assert_eq!(from_shell(&state, &account), None);
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.shell_key = Some(account::ShellKey {
        route: Some("ANTHROPIC_BASE_URL".into()),
        added: true,
        ..Default::default()
    });
    assert!(problem(&state, &account, 1_000).is_none());
    let (caption, tip) = from_shell(&state, &account).unwrap();
    assert_eq!(
        caption,
        "ANTHROPIC_BASE_URL from your shell isn't used here"
    );
    assert!(tip.contains("goes without it"), "{tip}");
    assert!(tip.contains("/accounts/1/settings.json"), "{tip}");
}

/// A plan that chats use in place of an inherited key keeps its figures, and
/// its row says which variables were held back.
#[test]
fn a_row_names_the_variables_its_chats_go_without() {
    let state = State::default();
    let mut account = account_with(Provider::Claude, 1, Some((0.4, 500)));
    assert_eq!(withheld_key_tip(&state, &account), None);
    let mut tip = |withheld: &[&str], approval_unread| {
        account
            .usage_for_test()
            .snapshot
            .as_mut()
            .unwrap()
            .shell_key = Some(account::ShellKey {
            withheld: withheld.iter().map(|&name| name.to_owned()).collect(),
            approval_unread,
            ..Default::default()
        });
        assert!(problem(&state, &account, 1_000).is_none());
        withheld_key_tip(&state, &account).unwrap()
    };
    assert_eq!(
        tip(&["ANTHROPIC_API_KEY"], false),
        "ANTHROPIC_API_KEY is set where cagents was started, but new chats go without it and use this account's own sign-in. To use it, add it to /accounts/1/settings.json, or run claude in a terminal and approve the key there."
    );
    assert_eq!(
        tip(&["ANTHROPIC_API_KEY"], true),
        "ANTHROPIC_API_KEY is set where cagents was started, but new chats go without it and use this account's own sign-in. cagents couldn't read whether you approved the key in Claude. To use it, add it to /accounts/1/settings.json."
    );
    assert_eq!(
        tip(&["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"], false),
        "ANTHROPIC_API_KEY and ANTHROPIC_AUTH_TOKEN are set where cagents was started, but new chats go without them and use this account's own sign-in. To use them, add them to /accounts/1/settings.json."
    );
    // Beside a key of the account's own, approving one changes nothing.
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.shell_key = Some(account::ShellKey {
        withheld: vec!["ANTHROPIC_API_KEY".into()],
        own_key: true,
        ..Default::default()
    });
    assert_eq!(
        withheld_key_tip(&state, &account).unwrap(),
        "ANTHROPIC_API_KEY is set where cagents was started, but new chats go without it and use the sign-in that /accounts/1/settings.json sets."
    );
}

/// A plan's own token from the environment isn't held back, and the row says
/// that it is used.
#[test]
fn a_row_names_the_shells_sign_in() {
    let state = State::default();
    let mut account = account_with(Provider::Claude, 1, Some((0.4, 500)));
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.shell_key = Some(account::ShellKey {
        sign_in: Some("FAKE_SIGN_IN".into()),
        withheld: vec!["ANTHROPIC_API_KEY".into()],
        ..Default::default()
    });
    assert!(problem(&state, &account, 1_000).is_none());
    let (caption, tip) = from_shell(&state, &account).unwrap();
    assert_eq!(caption, "FAKE_SIGN_IN from your shell is used here");
    assert!(tip.contains("instead of one stored"), "{tip}");
    assert!(tip.contains("ANTHROPIC_API_KEY is set"), "{tip}");
}

/// A Codex account from before new ones went without these settings says so,
/// and keeps figures its login still has.
#[test]
fn a_codex_row_off_its_plan_says_why() {
    let state = State::default();
    let now = 1_000;
    let mut account = account_with(Provider::Codex, 1, Some((0.4, 500)));
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.key_setting = Some("openai_base_url".into());
    assert!(problem(&state, &account, now).is_none());

    // Claude's too, whose tip names what to change.
    let mut claude = account_with(Provider::Claude, 1, Some((0.4, 500)));
    let snapshot = claude.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.key_setting = Some("ANTHROPIC_BASE_URL".into());
    assert!(problem(&state, &claude, now).is_none(), "keeps its figures");
    let tip = key_setting_tip(&state, &claude, "ANTHROPIC_BASE_URL");
    assert!(tip.contains("sets ANTHROPIC_BASE_URL"), "{tip}");
    assert!(tip.contains("can't tell who pays"), "{tip}");
    assert!(
        tip.ends_with("remove it from /accounts/1/settings.json."),
        "{tip}"
    );

    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    *snapshot = UsageSnapshot::state(UsageStatus::Unavailable, "no plan", now);
    snapshot.off_plan = true;
    let billed = problem(&state, &account, now).unwrap();
    assert_eq!(billed.text, "Not on a plan");
    assert_eq!(billed.tip.as_deref(), Some("no plan"));

    account
        .usage_for_test()
        .snapshot
        .as_mut()
        .unwrap()
        .key_setting = Some("model_provider".into());
    let elsewhere = problem(&state, &account, now).unwrap();
    assert_eq!(elsewhere.text, "Uses another provider");
    assert_eq!(
        elsewhere.tip.unwrap(),
        "This account's config.toml sets model_provider, so Codex sends its work there. cagents can't tell who pays for that, so it starts work here only when you choose this account or no plan has room. To use only the account's own sign-in, remove it from /accounts/1/config.toml. Other accounts may share that file."
    );
}

#[test]
fn a_meter_says_when_its_forecast_runs_it_out_before_the_reset() {
    use cagents_ui_accounts::forecast::Pace;
    let now = 1_790_000_000_000;
    let now_seconds = unix_seconds(now);
    let window = UsageWindow {
        key: "weekly".into(),
        kind: account::WindowKind::Weekly,
        label: "Weekly".into(),
        used: 0.4,
        resets_at: Some(now_seconds + 3 * 86_400),
        span_secs: Some(7 * 86_400),
        binding: false,
    };
    let at = now_seconds as u64 + 5 * 3_600;
    let forecast = |verdict| WindowForecast {
        kind: account::WindowKind::Weekly,
        left: 0.6,
        observed_at: now_seconds as u64,
        resets_at: Some(now_seconds as u64 + 3 * 86_400),
        period: 7 * 86_400,
        pace: Pace::Rough(1e-5),
        verdict,
    };
    let runs_out = forecast(Verdict::RunsOut {
        at,
        earliest: at - 3_600,
        latest: None,
        resets_at: Some(now_seconds as u64 + 3 * 86_400),
    });
    let lasts = forecast(Verdict::LastsUntilReset {
        resets_at: Some(now_seconds as u64 + 3 * 86_400),
    });
    let texts = |forecast: &WindowForecast, narrow: bool| {
        rendered_texts(
            meter(
                Ok(&window),
                Some(forecast),
                None,
                now,
                AccountUsageDisplay::Left,
                None,
                false,
                narrow,
            ),
            METER_WIDTH,
        )
    };
    let countdown = reset_countdown(&window, now).unwrap();
    let out = format!(
        "out {}",
        cagents_ui_accounts::forecast::approximate_moment(at, now_seconds as u64)
    );
    let wide = texts(&runs_out, false);
    assert!(wide.contains(&"60%".to_owned()), "{wide:?}");
    assert!(wide.contains(&format!("{out} · {countdown}")), "{wide:?}");
    // A narrow meter keeps only when it runs out.
    let narrow = texts(&runs_out, true);
    assert!(narrow.contains(&out), "{narrow:?}");
    // One already empty reads so, and keeps when it comes back instead.
    let empty = UsageWindow {
        used: 1.0,
        ..window.clone()
    };
    let spent = rendered_texts(
        meter(
            Ok(&empty),
            None,
            None,
            now,
            AccountUsageDisplay::Left,
            None,
            false,
            true,
        ),
        METER_WIDTH,
    );
    assert!(spent.contains(&countdown), "{spent:?}");
    assert!(!spent.contains(&"out now".to_owned()), "{spent:?}");
    // One that only the fastest plausible pace runs out says it may.
    let may = forecast(Verdict::MayRunOut {
        earliest: at,
        resets_at: Some(now_seconds as u64 + 3 * 86_400),
    });
    let maybe = texts(&may, false);
    assert!(
        maybe.contains(&format!("may run out · {countdown}")),
        "{maybe:?}"
    );
    // One that lasts says only when it resets.
    let lasting = texts(&lasts, false);
    assert!(lasting.contains(&countdown), "{lasting:?}");
    assert!(
        !lasting.iter().any(|text| text.starts_with("out ")),
        "{lasting:?}"
    );
}

/// The reader chose an account that is running out while another has
/// more to spare: its row says so, with the switch beside it.
#[test]
fn a_chosen_account_running_out_suggests_the_one_with_more_to_spare() {
    use cagents_ui_accounts::forecast::Pace;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let now = 1_790_000_000_000;
    app.account_ui.now_ms = now;
    let pinned = app.account_ui.add_managed_fixture(Provider::Claude, 301);
    let other = app.account_ui.add_managed_fixture(Provider::Claude, 302);
    let mut registry = app.account_ui.registry.clone();
    registry.set_default(&app.account_ui.account(&pinned).unwrap().account);
    app.account_ui.set_registry(registry);
    let next_up = |forecasts: &mut forecast::Forecasts| {
        forecasts.next_up.insert(
            Provider::Claude,
            forecast::NextUp {
                account: other.clone(),
                remaining_basis_points: 6_000,
                window_remaining_basis_points: 4_300,
                window: crate::account::routing::ScoredWindow::Session,
            },
        );
    };
    let mut forecasts = forecast::Forecasts::default();
    next_up(&mut forecasts);
    app.account_ui.forecasts = Arc::new(forecasts);
    // An account that lasts needs no advice.
    assert!(suggestion(&app, Provider::Claude).is_none());

    let now_seconds = unix_seconds(now) as u64;
    let mut forecasts = forecast::Forecasts::default();
    next_up(&mut forecasts);
    forecasts.accounts.insert(
        pinned.clone(),
        forecast::AccountForecast {
            weekly: Some(WindowForecast {
                kind: account::WindowKind::Weekly,
                left: 0.1,
                observed_at: now_seconds,
                resets_at: Some(now_seconds + 3 * 86_400),
                period: 7 * 86_400,
                pace: Pace::Rough(1e-5),
                verdict: Verdict::RunsOut {
                    at: now_seconds + 7_200,
                    earliest: now_seconds + 3_600,
                    latest: None,
                    resets_at: Some(now_seconds + 3 * 86_400),
                },
            }),
            session: None,
            chart: None,
        },
    );
    app.account_ui.forecasts = Arc::new(forecasts);
    assert_eq!(
        suggestion(&app, Provider::Claude).map(|(id, next)| (id.clone(), next.account.clone())),
        Some((pinned.clone(), other.clone()))
    );
    let name = app
        .account_ui
        .display_name(app.account_ui.account(&other).unwrap());
    let (_, layout) = table_layout(&app.account_ui, 1_200.0);
    let size = iced::Size::new(room(1_200.0), 900.0);
    let shown = rendered_texts(group(&app, Provider::Claude, &layout, None), size.width);
    assert!(
        shown.contains(&format!("{name} has more to spare")),
        "{shown:?}"
    );
    let switch = press(
        group(&app, Provider::Claude, &layout, None),
        size,
        &format!("Start new chats on {name}"),
    );
    assert!(
        matches!(switch.as_slice(), [Message::AccountUi(Action::SetDefault(id))] if *id == other),
        "{switch:?}"
    );

    // While cagents chooses, it moves on by itself.
    let mut registry = app.account_ui.registry.clone();
    registry.set_automatic(Provider::Claude);
    app.account_ui.set_registry(registry);
    assert!(suggestion(&app, Provider::Claude).is_none());
}

/// Each provider's accounts are a choice of where new chats start:
/// Automatic, or one account. While cagents chooses, the account it
/// starts on is marked as in use rather than as the reader's choice.
#[test]
fn the_account_new_chats_start_on_is_a_choice_that_says_who_made_it() {
    use crate::ui_controls::Choice;

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let first = app.account_ui.add_managed_fixture(Provider::Claude, 401);
    app.account_ui.add_managed_fixture(Provider::Claude, 402);
    let system = Account::system(Provider::Claude).id();
    // Listed, as a system login is once its CLI reports usage.
    app.account_ui
        .account_mut(&system)
        .unwrap()
        .usage_for_test()
        .present = true;
    let name = |app: &Cagents, id: &AccountId| {
        app.account_ui
            .display_name(app.account_ui.account(id).unwrap())
    };
    let size = iced::Size::new(room(1_200.0), 900.0);
    let labels = |app: &Cagents| {
        let (_, layout) = table_layout(&app.account_ui, 1_200.0);
        accessible(group(app, Provider::Claude, &layout, None), size)
            .into_iter()
            .map(|(label, _, _)| label)
            .collect::<Vec<_>>()
    };
    let texts = |app: &Cagents| {
        let (_, layout) = table_layout(&app.account_ui, 1_200.0);
        rendered_texts(group(app, Provider::Claude, &layout, None), size.width)
    };

    // While cagents chooses, it starts on the system login.
    let starts = app.starts_new_work(Provider::Claude).unwrap();
    assert_eq!(starts.default, None);
    assert_eq!(app.default_account(Provider::Claude).id(), system);
    let state = &app.account_ui;
    assert_eq!(
        choice_of(&starts, state.account(&system).unwrap()),
        Choice::InUse
    );
    assert_eq!(
        choice_of(&starts, state.account(&first).unwrap()),
        Choice::Off
    );
    let shown = labels(&app);
    for label in [
        format!("Auto for {}", Provider::Claude.label()),
        format!("Start new chats on {}", name(&app, &system)),
        format!("Start new chats on {}", name(&app, &first)),
    ] {
        assert!(shown.contains(&label), "{label}: {shown:?}");
    }
    // A screen reader hears radio buttons, with Auto checked and
    // the account it chose saying so.
    let automatic_name = format!("Auto for {}", Provider::Claude.label());
    let (_, layout) = table_layout(&app.account_ui, 1_200.0);
    let heard = radios(group(&app, Provider::Claude, &layout, None), size);
    let heard_as = |heard: &[(String, bool, Option<String>)], label: &str| {
        heard
            .iter()
            .find(|(name, _, _)| name == label)
            .map(|(_, checked, description)| (*checked, description.clone()))
            .unwrap_or_else(|| panic!("a radio named {label:?}: {heard:?}"))
    };
    let automatic_tip =
        "cagents picks the account for each new chat by what every account has left".to_owned();
    assert_eq!(
        heard_as(&heard, &automatic_name),
        (true, Some(automatic_tip.clone()))
    );
    let (checked, description) = heard_as(
        &heard,
        &format!("Start new chats on {}", name(&app, &system)),
    );
    assert!(!checked);
    assert!(
        description.is_some_and(|description| description.contains("chosen automatically")),
        "{heard:?}"
    );
    assert_eq!(
        heard_as(
            &heard,
            &format!("Start new chats on {}", name(&app, &first))
        ),
        (false, None)
    );
    let shown = texts(&app);
    assert!(shown.contains(&"Auto".to_owned()), "{shown:?}");
    // The choice is the radio, not a badge beside a name.
    for badge in ["Default", "Used for new chats", "Most to spare"] {
        assert!(!shown.contains(&badge.to_owned()), "{badge}: {shown:?}");
    }
    let (_, layout) = table_layout(&app.account_ui, 1_200.0);
    let chosen = press(
        group(&app, Provider::Claude, &layout, None),
        size,
        &format!("Start new chats on {}", name(&app, &first)),
    );
    assert!(
        matches!(chosen.as_slice(), [Message::AccountUi(Action::SetDefault(id))] if *id == first),
        "{chosen:?}"
    );

    // The status bar's list says "Auto" beneath the accounts and uses
    // the short account name ("Own login") without repeating the provider.
    let list = rendered_texts(app.account_popover_content(), 360.0);
    assert_eq!(new_chats_start_on(&app).as_deref(), Some("Auto"));
    assert!(!list.contains(&"Default".to_owned()), "{list:?}");
    assert!(!list.contains(&"Managed account".to_owned()), "{list:?}");
    assert!(!list.contains(&"Linked account".to_owned()), "{list:?}");
    let system_short = app
        .account_ui
        .short_name(app.account_ui.account(&system).unwrap());
    assert_eq!(
        list.iter().filter(|text| **text == system_short).count(),
        1,
        "{list:?}"
    );
    // An account's details offer to start new chats on it.
    fn details<'a>(app: &'a Cagents, id: &AccountId) -> Element<'a, Message> {
        widget::column::with_children(
            app.account_popover_details(app.account_ui.account(id).unwrap()),
        )
        .into()
    }
    let use_it = format!("Use for new {} chats", Provider::Claude.label());
    let pressed = press(
        details(&app, &first),
        iced::Size::new(360.0, 900.0),
        &use_it,
    );
    assert!(
        matches!(pressed.as_slice(), [Message::AccountUi(Action::SetDefault(id))] if *id == first),
        "{pressed:?}"
    );
    // The composer's picker chooses this conversation's account and
    // checks it, so its rows do not name the one new chats use.
    let offered: Vec<&str> = app.account_ui.choices(app.settings.account_usage_display).0
        [&Provider::Claude]
        .accounts
        .iter()
        .map(|choice| choice.detail.as_str())
        .collect();
    assert!(
        offered.iter().all(|detail| !detail.contains("new chats")),
        "{offered:?}"
    );

    // A default the reader chose is their choice, and Auto is not.
    let mut registry = app.account_ui.registry.clone();
    registry.set_default(&app.account_ui.account(&first).unwrap().account);
    app.account_ui.set_registry(registry);
    let starts = app.starts_new_work(Provider::Claude).unwrap();
    assert_eq!(starts.default.as_ref(), Some(&first));
    let state = &app.account_ui;
    assert_eq!(
        choice_of(&starts, state.account(&first).unwrap()),
        Choice::Chosen
    );
    assert_eq!(
        choice_of(&starts, state.account(&system).unwrap()),
        Choice::Off
    );
    let (_, layout) = table_layout(&app.account_ui, 1_200.0);
    let heard = radios(group(&app, Provider::Claude, &layout, None), size);
    assert_eq!(
        heard_as(&heard, &automatic_name),
        (false, Some(automatic_tip))
    );
    assert_eq!(
        heard_as(
            &heard,
            &format!("Start new chats on {}", name(&app, &first))
        ),
        (true, None)
    );
    assert_eq!(
        heard_as(
            &heard,
            &format!("Start new chats on {}", name(&app, &system))
        ),
        (false, None)
    );
    let chosen = app
        .account_ui
        .short_name(app.account_ui.account(&first).unwrap());
    assert_eq!(new_chats_start_on(&app), Some(chosen));
    let chosen = accessible(details(&app, &first), iced::Size::new(360.0, 900.0));
    assert!(
        !chosen.iter().any(|(label, _, _)| *label == use_it),
        "it already is: {chosen:?}"
    );
    let (_, layout) = table_layout(&app.account_ui, 1_200.0);
    let automatic = press(
        group(&app, Provider::Claude, &layout, None),
        size,
        &format!("Auto for {}", Provider::Claude.label()),
    );
    assert!(
        matches!(
            automatic.as_slice(),
            [Message::AccountUi(Action::SetAutomatic(Provider::Claude))]
        ),
        "{automatic:?}"
    );
}

/// With several accounts to go to, the one named for new chats is the one the
/// background service would choose: whose allowance would otherwise expire
/// unused, though another has more left.
#[test]
fn new_chats_are_said_to_start_where_the_background_service_starts_them() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.account_ui.now_ms = now_ms();
    let provider = Provider::Claude;
    let [default, fuller, sooner] =
        [421, 422, 423].map(|key| app.account_ui.add_managed_fixture(provider, key));
    let account = app.account_ui.account(&default).unwrap().account.clone();
    app.choose_accounts_for_test(|registry| registry.set_default(&account));
    const HOUR: i64 = 3_600;
    for (id, used, resets_in) in [
        (&default, 1.0, 72 * HOUR),
        (&fuller, 0.2, 144 * HOUR),
        (&sooner, 0.4, 72 * HOUR),
    ] {
        app.account_ui.set_session_usage_fixture(id, Some(used));
        let now = unix_seconds(app.account_ui.now_ms);
        let state = app.account_ui.account_mut(id).unwrap();
        let snapshot = state.usage_for_test().snapshot.as_mut().unwrap();
        let window = &mut snapshot.windows[0];
        window.kind = account::WindowKind::Weekly;
        window.span_secs = Some(7 * 24 * 3_600);
        window.resets_at = Some(now + resets_in);
    }
    assert_eq!(
        app.account_ui
            .new_work_account(provider, app.account_ui.now_ms)
            .id(),
        sooner
    );
}

/// Left to cagents, new work starts on a plan with room rather than a key. A
/// key the reader made the default stays where it starts.
#[test]
fn new_work_starts_on_a_key_only_where_the_reader_chose_it() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.account_ui.now_ms = now_ms();
    let provider = Provider::Claude;
    let system = Account::system(provider);
    let plan = app.account_ui.add_managed_fixture(provider, 431);
    let mut key = UsageSnapshot::state(UsageStatus::Ok, "", app.account_ui.now_ms);
    key.charge_to_setting("ANTHROPIC_API_KEY");
    let usage = app
        .account_ui
        .account_mut(&system.id())
        .unwrap()
        .usage_for_test();
    usage.present = true;
    usage.snapshot = Some(key);
    let starts = |app: &crate::app::Cagents| {
        app.account_ui
            .new_work_account(provider, app.account_ui.now_ms)
            .id()
    };
    app.account_ui.set_session_usage_fixture(&plan, Some(1.0));
    assert_eq!(starts(&app), system.id(), "nothing waits for a spent plan");
    // One that was read too long ago, or never, is tried before the key.
    app.account_ui.set_session_usage_fixture(&plan, Some(0.1));
    let state = app.account_ui.account_mut(&plan).unwrap();
    let read = state.usage_for_test().snapshot.as_mut().unwrap();
    read.observed_at -= 25 * 60_000;
    assert_eq!(starts(&app), plan);
    let state = app.account_ui.account_mut(&plan).unwrap();
    state.usage_for_test().snapshot = None;
    assert_eq!(starts(&app), plan);
    // One that was never set up takes none.
    let state = app.account_ui.account_mut(&plan).unwrap();
    state.usage_for_test().present = false;
    assert_eq!(starts(&app), system.id());
    let state = app.account_ui.account_mut(&plan).unwrap();
    state.usage_for_test().present = true;
    app.account_ui.set_session_usage_fixture(&plan, Some(0.4));
    assert_eq!(starts(&app), plan);
    app.choose_accounts_for_test(|registry| registry.set_default(&system));
    assert_eq!(starts(&app), system.id());
}

/// New work starts on an added account's own key where the provider's own login
/// was never set up or is signed out, whether it is left to cagents or that
/// login is the default. It waits for one that is only spent.
#[test]
fn new_work_starts_on_an_added_key_where_the_own_login_is_missing() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.account_ui.now_ms = now_ms();
    let provider = Provider::Claude;
    let now = app.account_ui.now_ms;
    let system = Account::system(provider).id();
    let added = app.account_ui.add_managed_fixture(provider, 441);
    let mut key = UsageSnapshot::state(UsageStatus::Ok, "", now);
    key.charge_to_setting("ANTHROPIC_API_KEY");
    let state = app.account_ui.account_mut(&added).unwrap();
    state.usage_for_test().snapshot = Some(key);
    for (status, starts) in [
        (None, &added),
        (Some(UsageStatus::NeedsLogin), &added),
        (Some(UsageStatus::Limited), &system),
    ] {
        match status {
            None => app.account_ui.never_set_up_for_test(provider),
            Some(status) => app.account_ui.set_answer_for_test(provider, status, None),
        }
        for chosen in [false, true] {
            app.choose_accounts_for_test(|registry| match chosen {
                true => registry.set_default(&Account::system(provider)),
                false => registry.set_automatic(provider),
            });
            let account = app.account_ui.new_work_account(provider, now);
            assert_eq!(account.id(), *starts, "{status:?} {chosen}");
        }
    }
}

/// While the reader's default is out, new chats start on another account.
/// The default stays their choice, and the pane and the status bar's list
/// both show where new chats start meanwhile.
#[test]
fn a_default_that_is_out_says_where_new_chats_start_meanwhile() {
    use crate::ui_controls::Choice;

    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.account_ui.now_ms = now_ms();
    let provider = Provider::Claude;
    let default = app.account_ui.add_managed_fixture(provider, 411);
    let other = app.account_ui.add_managed_fixture(provider, 412);
    let account = app.account_ui.account(&default).unwrap().account.clone();
    app.choose_accounts_for_test(|registry| registry.set_default(&account));
    app.account_ui
        .set_session_usage_fixture(&default, Some(0.9));
    app.account_ui.set_session_usage_fixture(&other, Some(0.1));
    let choices = |app: &Cagents| {
        let starts = app.starts_new_work(provider).unwrap();
        [&default, &other].map(|id| choice_of(&starts, app.account_ui.account(id).unwrap()))
    };
    // The list names the reader's choice throughout, and says where new
    // chats start while it can't take them.
    let instead = |app: &Cagents| {
        assert_eq!(
            new_chats_start_on(app),
            Some(
                app.account_ui
                    .short_name(app.account_ui.account(&default).unwrap())
            )
        );
        rendered_texts(app.account_popover_content(), 420.0)
            .iter()
            .any(|text| text.contains(" is out, so they start on "))
    };
    // It is used until it is out, however little is left.
    assert_eq!(choices(&app), [Choice::Chosen, Choice::Off]);
    assert!(!instead(&app));

    app.account_ui
        .set_session_usage_fixture(&default, Some(1.0));
    assert_eq!(choices(&app), [Choice::Chosen, Choice::InUse]);
    assert!(instead(&app));
    let default_details = rendered_texts(
        widget::column::with_children(
            app.account_popover_details(app.account_ui.account(&default).unwrap()),
        )
        .into(),
        360.0,
    );
    assert!(
        default_details.iter().any(
            |text| text.contains("You chose this account for new Claude Code chats. It is out")
        ),
        "{default_details:?}"
    );
    // New chats already start on the other account, so nothing is suggested.
    let mut forecasts = forecast::Forecasts::default();
    forecasts.next_up.insert(
        provider,
        forecast::NextUp {
            account: other.clone(),
            remaining_basis_points: 9_000,
            window_remaining_basis_points: 5_000,
            window: crate::account::routing::ScoredWindow::Session,
        },
    );
    app.account_ui.forecasts = Arc::new(forecasts);
    assert!(suggestion(&app, provider).is_none());

    // It can be made the default in turn.
    let name = |id: &AccountId| {
        app.account_ui
            .display_name(app.account_ui.account(id).unwrap())
            .to_owned()
    };
    let size = iced::Size::new(room(1_200.0), 900.0);
    let (_, layout) = table_layout(&app.account_ui, 1_200.0);
    let pressed = press(
        group(&app, provider, &layout, None),
        size,
        &format!("Start new chats on {}", name(&other)),
    );
    assert!(
        matches!(pressed.as_slice(), [Message::AccountUi(Action::SetDefault(id))] if *id == other),
        "{pressed:?}"
    );
    // With no other account to take it, new chats wait for the default.
    app.account_ui.set_session_usage_fixture(&other, Some(1.0));
    assert_eq!(choices(&app), [Choice::Chosen, Choice::Off]);
    assert!(!instead(&app));
}

/// A new chat's composer says why it starts on another account than the
/// default, both where it shows that account and where it still shows the
/// default, which ran out after the draft was opened.
#[test]
fn a_new_chat_says_why_it_leaves_the_default() {
    use crate::account::routing::Hold;

    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.account_ui.now_ms = now_ms();
    let provider = Provider::Claude;
    let [default, other] = [413, 414].map(|key| app.account_ui.add_managed_fixture(provider, key));
    let account = |app: &Cagents, id| app.account_ui.account(id).unwrap().account.clone();
    let chosen = account(&app, &default);
    app.choose_accounts_for_test(|registry| registry.set_default(&chosen));
    app.account_ui.set_session_usage_fixture(&other, Some(0.1));
    let said = |app: &Cagents, hold: Hold| {
        [&default, &other].map(|id| {
            let mut recipe = crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: "/elsewhere".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            };
            account(app, id).bind_home(&mut recipe).unwrap();
            hold.record(&mut recipe);
            let accounts = app.chat_accounts(provider, &recipe).unwrap();
            assert!(
                accounts
                    .choices
                    .iter()
                    .any(|choice| choice.selected && choice.id == id)
            );
            accounts.rerouted
        })
    };
    app.account_ui
        .set_session_usage_fixture(&default, Some(0.9));
    assert_eq!(said(&app, Hold::Preferred), [None, None]);

    app.account_ui
        .set_session_usage_fixture(&default, Some(1.0));
    assert_eq!(
        said(&app, Hold::Preferred),
        [
            Some("This account is out, so new chats start on another until it has usage again."),
            Some(
                "The account you chose for new chats is out, so they start here until it has usage again."
            ),
        ]
    );
    // One the reader picked for the chat stays, so there is nothing to say.
    assert_eq!(said(&app, Hold::Pinned), [None, None]);

    let now = app.account_ui.now_ms;
    app.account_ui
        .account_mut(&default)
        .unwrap()
        .usage_for_test()
        .snapshot = Some(UsageSnapshot::state(UsageStatus::NeedsLogin, "", now));
    assert_eq!(
        said(&app, Hold::Preferred),
        [
            Some("This account isn't signed in, so new chats start on another until it is."),
            Some(
                "The account you chose for new chats isn't signed in, so they start here until it is."
            ),
        ]
    );
}

/// A heading folds its accounts away, and shows their history above
/// them once there is some or on request.
#[test]
fn a_heading_folds_its_accounts_and_shows_their_history() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let now = 1_790_000_000_000;
    app.account_ui.now_ms = now;
    let id = Account::system(Provider::Claude).id();
    let account = app.account_ui.account_mut(&id).unwrap();
    account.usage_for_test().present = true;
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
    snapshot.windows = vec![UsageWindow {
        key: "weekly".into(),
        kind: account::WindowKind::Weekly,
        label: "Weekly".into(),
        used: 0.4,
        resets_at: Some(unix_seconds(now) + 3 * 86_400),
        span_secs: Some(7 * 86_400),
        binding: false,
    }];
    account.usage_for_test().snapshot = Some(snapshot.clone());

    let input = forecast::Input {
        id: id.clone(),
        name: "claude".into(),
        cache_key: None,
        account: Account::system(Provider::Claude),
        snapshot: Some(snapshot),
        listed: true,
        enabled: true,
        signed_in: true,
    };
    app.account_ui.forecasts = Arc::new(forecast::compute_from_remote_result(
        vec![input],
        Ok(None),
        &forecast::Forecasts::default(),
        now,
        forecast::ChartRange::ThreeDays,
    ));
    let toggle = format!("{} usage history", Provider::Claude.label());
    let texts = |app: &Cagents, width: f32| {
        let (_, layout) = table_layout(&app.account_ui, width);
        rendered_texts(group(app, Provider::Claude, &layout, None), room(width))
    };
    let account_name = |app: &Cagents| {
        let state = &app.account_ui;
        state.short_name_with_dispute(state.account(&id).unwrap(), false)
    };
    // With no history to show, it takes no room, and its control offers none.
    for width in [1_400.0, 560.0] {
        let shown = texts(&app, width);
        assert!(shown.contains(&account_name(&app)), "{shown:?}");
        assert!(
            !shown.iter().any(|text| text.contains("istory")
                || text.contains("Nothing")
                || text.contains("No pace yet")
                || text == "7 days"),
            "width {width}: {shown:?}"
        );
    }
    app.settings
        .set_usage_history_shown(Provider::Claude, Some(true));
    assert!(!app.shows_usage_history(Provider::Claude));
    let (_, layout) = table_layout(&app.account_ui, 1_400.0);
    let enabled = accessible(
        group(&app, Provider::Claude, &layout, None),
        iced::Size::new(room(1_400.0), 2_000.0),
    )
    .into_iter()
    .find(|(name, _, _)| *name == toggle)
    .map(|(_, _, enabled)| enabled);
    assert_eq!(enabled, Some(false));
    let forecasts = Arc::get_mut(&mut app.account_ui.forecasts).unwrap();
    for forecast in forecasts.providers.values_mut() {
        forecast.charts_further_back = true;
    }
    // The heading's controls, its history toggle among them, all fit in
    // the heading, apart.
    let size = iced::Size::new(room(1_400.0), 2_000.0);
    let (_, layout) = table_layout(&app.account_ui, 1_400.0);
    let controls = accessible(group(&app, Provider::Claude, &layout, None), size);
    let bounds = |label: String| {
        controls
            .iter()
            .find(|(name, _, _)| *name == label)
            .map(|(_, bounds, _)| *bounds)
            .unwrap_or_else(|| panic!("a control named {label:?}: {controls:?}"))
    };
    let history = bounds(toggle);
    let menu = bounds(format!("{} actions", Provider::Claude.label()));
    let account = app.account_ui.account(&id).unwrap();
    let account_actions = bounds(format!(
        "Actions for {}",
        app.account_ui.display_name(account)
    ));
    for control in [history, menu] {
        assert!(control.x + control.width <= size.width + 0.5, "{control:?}");
    }
    assert!(history.x + history.width <= menu.x, "{history:?} {menu:?}");
    // The heading's menu lines up with each row's.
    assert!(
        (menu.x + menu.width - (account_actions.x + account_actions.width)).abs() < 1.0,
        "{menu:?} {account_actions:?}"
    );
    // Folded, the heading stays and its accounts go.
    drop(app.update(Message::AccountUi(Action::Collapse(Provider::Claude))));
    let folded = texts(&app, 1_400.0);
    assert!(
        folded.contains(&Provider::Claude.label().to_owned()),
        "{folded:?}"
    );
    assert!(!folded.contains(&account_name(&app)), "{folded:?}");
    drop(app.update(Message::AccountUi(Action::Collapse(Provider::Claude))));
    assert!(texts(&app, 1_400.0).contains(&account_name(&app)));
}

/// Several accounts have a figure for what they have left together. One
/// account's row already says it.
#[test]
fn accounts_have_a_figure_together_only_where_there_are_several() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let now = 1_790_000_000_000;
    app.account_ui.now_ms = now;
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
    snapshot.windows = vec![UsageWindow {
        key: "weekly".into(),
        kind: account::WindowKind::Weekly,
        label: "Weekly".into(),
        used: 0.4,
        resets_at: Some(unix_seconds(now) + 3 * 86_400),
        span_secs: Some(7 * 86_400),
        binding: false,
    }];
    let second = app.account_ui.add_managed_fixture(Provider::Claude, 7104);
    let second = app.account_ui.account(&second).unwrap().account.clone();
    let accounts = [Account::system(Provider::Claude), second];
    for (count, leads) in [(1, false), (2, true)] {
        let inputs = accounts[..count]
            .iter()
            .map(|account| forecast::Input {
                id: account.id(),
                name: "claude".into(),
                cache_key: None,
                account: account.clone(),
                snapshot: Some(snapshot.clone()),
                listed: true,
                enabled: true,
                signed_in: true,
            })
            .collect();
        app.account_ui.forecasts = Arc::new(forecast::compute_from_remote_result(
            inputs,
            Ok(None),
            &forecast::Forecasts::default(),
            now,
            forecast::ChartRange::ThreeDays,
        ));
        let left = pool_left(&app, Provider::Claude);
        assert_eq!(
            left.as_ref().map(|left| left.text.as_str()),
            leads.then_some("60% left"),
            "{count}"
        );
        // Where cagents picks the account, its row has the figure and says
        // whose it is.
        let row = automatic_row(Provider::Claude, true, &layout(1_400.0), left);
        assert_eq!(
            accessible(row, iced::Size::new(room(1_400.0), 100.0))
                .iter()
                .any(|(name, _, _)| name == "Week: 60% left across all accounts"),
            leads,
            "{count}"
        );
    }
}

/// What runs out first is in the accounts' own rows, so a heading says it
/// only while they are folded away.
#[test]
fn only_a_folded_heading_says_what_runs_out_first() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let id = app.account_ui.add_managed_fixture(Provider::Claude, 7105);
    let now = 1_790_000_000_000;
    app.account_ui.now_ms = now;
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
    snapshot.windows = vec![UsageWindow {
        key: "weekly".into(),
        kind: account::WindowKind::Weekly,
        label: "Weekly".into(),
        used: 1.0,
        resets_at: Some(unix_seconds(now) + 3 * 86_400),
        span_secs: Some(7 * 86_400),
        binding: false,
    }];
    let account = app.account_ui.account(&id).unwrap().account.clone();
    let mut forecasts = forecast::compute_from_remote_result(
        vec![forecast::Input {
            id: id.clone(),
            name: "claude".into(),
            cache_key: None,
            account,
            snapshot: Some(snapshot),
            listed: true,
            enabled: true,
            signed_in: true,
        }],
        Ok(None),
        &forecast::Forecasts::default(),
        now,
        forecast::ChartRange::ThreeDays,
    );
    let forecast = forecasts.providers.get_mut(&Provider::Claude).unwrap();
    forecast.pool.verdict = cagents_ui_accounts::forecast::PoolVerdict::NextSpent {
        account: 0,
        until: None,
    };
    app.account_ui.forecasts = Arc::new(forecasts);
    let spent = format!(
        "{} is spent",
        app.account_ui
            .name(app.account_ui.account(&id).unwrap(), false)
    );
    let says = |app: &Cagents| {
        let (_, layout) = table_layout(&app.account_ui, 1_200.0);
        rendered_texts(group(app, Provider::Claude, &layout, None), room(1_200.0)).contains(&spent)
    };
    assert!(!says(&app));
    drop(app.update(Message::AccountUi(Action::Collapse(Provider::Claude))));
    assert!(says(&app));
}

/// The range picked for the usage charts is the one the app starts with.
#[test]
fn the_chart_range_is_remembered() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.toml");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings_path = Some(path.clone());
    app.settings_write_blocked = false;
    let task = app.update(Message::AccountUi(Action::ChartRange(
        forecast::ChartRange::SevenDays,
    )));
    crate::app::tests::settle_settings_task(&mut app, task);
    let mut saved = crate::settings::load(&path).unwrap();
    let mut started = crate::app::tests::context_inspector_test_app(false);
    started.account_ui.start_chart_range(&saved);
    assert_eq!(
        started.account_ui.table.range,
        forecast::ChartRange::SevenDays
    );
    // A range this build doesn't offer reads as the default.
    saved.usage_history_days = 30;
    started.account_ui.start_chart_range(&saved);
    assert_eq!(
        started.account_ui.table.range,
        forecast::ChartRange::ThreeDays
    );
}

/// A provider with usage history shows it without being asked, even when
/// none of it falls in the chart's range, until the person hides it: a choice
/// kept in the settings, for that provider alone.
#[test]
fn usage_history_shows_by_default_until_hidden() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.toml");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let mut other = crate::app::tests::context_inspector_test_app(false);
    for app in [&mut app, &mut other] {
        app.settings_path = Some(path.clone());
        app.settings_write_blocked = false;
    }
    // One cagents added stays listed while its CLI is missing.
    app.account_ui.add_managed_fixture(Provider::Claude, 8802);
    let now = 1_790_000_000_000;
    app.account_ui.now_ms = now;
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
    snapshot.windows = vec![UsageWindow {
        key: "weekly".into(),
        kind: account::WindowKind::Weekly,
        label: "Weekly".into(),
        used: 0.4,
        resets_at: Some(unix_seconds(now) + 3 * 86_400),
        span_secs: Some(7 * 86_400),
        binding: false,
    }];
    let inputs = [Provider::Claude, Provider::Codex]
        .map(|provider| forecast::Input {
            id: Account::system(provider).id(),
            name: provider.label().into(),
            cache_key: None,
            account: Account::system(provider),
            snapshot: Some(snapshot.clone()),
            listed: true,
            enabled: true,
            signed_in: true,
        })
        .into();
    let mut forecasts = forecast::compute_from_remote_result(
        inputs,
        Ok(Some(Default::default())),
        &forecast::Forecasts::default(),
        now,
        forecast::ChartRange::ThreeDays,
    );
    for forecast in forecasts.providers.values_mut() {
        forecast.chart = None;
        forecast.charts_further_back = true;
    }
    app.account_ui.forecasts = Arc::new(forecasts);
    let shows = |app: &Cagents, provider| {
        let (_, layout) = table_layout(&app.account_ui, 1_400.0);
        let texts = rendered_texts(group(app, provider, &layout, None), room(1_400.0));
        // What the chart waits for is said in its place, and nowhere else.
        assert!(
            !texts.iter().any(|text| text.contains("No pace yet")),
            "{texts:?}"
        );
        texts
            .iter()
            .any(|text| text == "Nothing from the last 3 days")
    };
    assert!(shows(&app, Provider::Claude));
    assert!(shows(&app, Provider::Codex));

    let control = |app: &Cagents| {
        let (_, layout) = table_layout(&app.account_ui, 1_400.0);
        accessible(
            group(app, Provider::Claude, &layout, None),
            iced::Size::new(room(1_400.0), 2_000.0),
        )
        .iter()
        .any(|(name, _, _)| *name == format!("{} usage history", Provider::Claude.label()))
    };
    // The control is there exactly where there is history in view to hide:
    // not under a folded heading, nor for a CLI that went missing.
    assert!(control(&app));
    drop(app.update(Message::AccountUi(Action::Collapse(Provider::Claude))));
    assert!(!control(&app));
    drop(app.update(Message::AccountUi(Action::Collapse(Provider::Claude))));
    app.account_ui.installed.insert(Provider::Claude, false);
    assert!(!control(&app));
    assert!(!shows(&app, Provider::Claude));
    app.account_ui.installed.insert(Provider::Claude, true);

    let task = app.update(Message::AccountUi(Action::History(Provider::Claude)));
    crate::app::tests::settle_settings_task(&mut app, task);
    let saved = crate::settings::load(&path).unwrap();
    assert_eq!(saved.usage_history_shown(Provider::Claude), Some(false));
    // Another open window takes the choice, and its own saves keep it.
    drop(other.update(Message::SharedPreferencesObserved {
        generation: other.settings_persistence.ack_generation,
        settings: Box::new(saved),
    }));
    for settings in [&other.settings, &*other.settings_persistence.base] {
        assert_eq!(settings.usage_history_shown(Provider::Claude), Some(false));
    }
    assert!(!shows(&app, Provider::Claude));
    assert!(shows(&app, Provider::Codex));
    assert_eq!(
        app.settings.usage_history_shown(Provider::Claude),
        Some(false)
    );
    assert_eq!(app.settings.usage_history_shown(Provider::Codex), None);

    drop(app.update(Message::AccountUi(Action::History(Provider::Claude))));
    assert!(shows(&app, Provider::Claude));
}

/// A managed Codex account whose own settings differ from the shared ones,
/// its menu open and the person having asked for the shared ones.
pub(in crate::app) fn own_settings_kept(app: &mut Cagents) -> (AccountId, Task<Message>) {
    let account = app.account_ui.add_managed_fixture(Provider::Codex, 71);
    app.account_ui.table.menu = Some(account.clone());
    let task = app.update(Message::AccountUi(Action::OwnSettingsChanged {
        id: account.clone(),
        own: false,
        result: Ok(Some(crate::account::home::OwnSettings {
            own: true,
            differs: true,
        })),
    }));
    (account, task)
}

#[test]
fn only_a_codex_account_that_cagents_made_has_its_own_settings_to_choose() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let codex = app.account_ui.add_managed_fixture(Provider::Codex, 71);
    let claude = app.account_ui.add_managed_fixture(Provider::Claude, 72);
    let (linked, _home) = linked_home(&mut app);
    let offered =
        |id: &AccountId| own_settings_key(&app.account_ui.account(id).unwrap().account).is_some();
    assert!(offered(&codex));
    assert!(!offered(&claude));
    assert!(!offered(&linked));
    assert!(!offered(&Account::system(Provider::Codex).id()));
}

#[test]
fn an_answer_about_own_settings_after_the_menu_closed_asks_nothing() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let account = app.account_ui.add_managed_fixture(Provider::Codex, 71);
    let kept = crate::account::home::OwnSettings {
        own: true,
        differs: true,
    };
    drop(app.update(Message::AccountUi(Action::OwnSettingsRead {
        id: account.clone(),
        result: Ok(Some(kept)),
    })));
    drop(app.update(Message::AccountUi(Action::OwnSettingsChanged {
        id: account.clone(),
        own: false,
        result: Ok(Some(kept)),
    })));
    assert_eq!(app.account_ui.table.own_settings, None);
    assert_eq!(app.account_ui.table.confirm_shared, None);

    let (account, _) = own_settings_kept(&mut app);
    assert_eq!(app.account_ui.table.confirm_shared, Some(account.clone()));
    drop(app.update(Message::AccountUi(Action::OwnSettingsChanged {
        id: account,
        own: false,
        result: Ok(Some(crate::account::home::OwnSettings {
            own: false,
            differs: false,
        })),
    })));
    assert_eq!(app.account_ui.table.confirm_shared, None, "answered");
}

/// A row that says its account uses another provider is put right at once,
/// also where its menu was closed before the answer came.
#[test]
fn an_account_back_on_the_shared_settings_is_checked_again() {
    for menu_open in [true, false] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let account = app.account_ui.add_managed_fixture(Provider::Codex, 71);
        app.account_ui.table.menu = menu_open.then(|| account.clone());
        let mut checks_after = |own, now_own| {
            drop(app.update(Message::AccountUi(Action::OwnSettingsChanged {
                id: account.clone(),
                own,
                result: Ok(Some(crate::account::home::OwnSettings {
                    own: now_own,
                    differs: now_own,
                })),
            })));
            let state = app.account_ui.account(&account).unwrap();
            state.schedule().in_flight(now_ms())
        };
        assert!(!checks_after(true, true));
        assert!(!checks_after(false, true), "it kept its own");
        assert!(checks_after(false, false));
    }
}

/// A check that may have read the old settings doesn't stand in for the one
/// owed, which follows it.
#[test]
fn the_check_owed_after_going_back_follows_one_that_is_too_recent() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let account = app.account_ui.add_managed_fixture(Provider::Codex, 71);
    let back = |app: &mut Cagents| {
        drop(app.update(Message::AccountUi(Action::OwnSettingsChanged {
            id: account.clone(),
            own: false,
            result: Ok(Some(crate::account::home::OwnSettings {
                own: false,
                differs: false,
            })),
        })));
    };
    let schedule = |app: &mut Cagents, checked: Option<u64>| {
        let state = app.account_ui.account_mut(&account).unwrap();
        *state.schedule_for_test() = Schedule::default();
        if let Some(checked) = checked {
            state.schedule_for_test().start(Trigger::Manual, checked);
            state.schedule_for_test().succeed(checked);
        }
    };
    let owed = |app: &Cagents| {
        let state = app.account_ui.account(&account).unwrap();
        (state.queued, state.schedule().in_flight(now_ms()))
    };

    schedule(&mut app, Some(now_ms()));
    back(&mut app);
    assert_eq!(owed(&app), (Some(Trigger::Manual), false));
    drop(app.update(Message::AccountUi(Action::ManualReady)));
    assert_eq!(owed(&app), (Some(Trigger::Manual), false), "too soon");
    schedule(&mut app, None);
    drop(app.update(Message::AccountUi(Action::ManualReady)));
    assert_eq!(owed(&app), (None, true));

    // One under way may have read the old settings.
    back(&mut app);
    assert_eq!(owed(&app), (Some(Trigger::Manual), true));
}

#[test]
fn a_device_that_cannot_say_whether_settings_are_its_own_is_not_offered_them() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let account = app.account_ui.add_managed_fixture(Provider::Codex, 71);
    app.account_ui.table.menu = Some(account.clone());
    let offered = |app: &Cagents| {
        accessible(open_menu(app).unwrap(), iced::Size::new(400.0, 600.0))
            .iter()
            .any(|(name, _, _)| name == "Own settings")
    };
    assert!(
        offered(&app),
        "it has its place while the answer is on its way"
    );
    drop(app.update(Message::AccountUi(Action::OwnSettingsRead {
        id: account.clone(),
        result: Ok(None),
    })));
    assert!(!offered(&app));
}

#[test]
fn in_use_warning_names_panes_not_cards_for_linked_homes() {
    let singular = accessible(in_use_warning(1, true), iced::Size::new(300.0, 120.0));
    let plural = accessible(in_use_warning(3, true), iced::Size::new(300.0, 120.0));
    assert!(
        singular
            .iter()
            .any(|(name, _, _)| name.contains("1 open pane uses this home")),
        "{singular:#?}"
    );
    assert!(
        plural
            .iter()
            .any(|(name, _, _)| name.contains("3 open panes use this home")),
        "{plural:#?}"
    );
    assert!(
        !singular
            .iter()
            .chain(plural.iter())
            .any(|(name, _, _)| name.to_lowercase().contains("card")),
        "user-facing warning must not leak internal 'card' term"
    );
}
