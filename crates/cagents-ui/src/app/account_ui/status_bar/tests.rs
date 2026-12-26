use super::*;
use crate::app::tests::context_inspector_test_app;

const NOW: Millis = 1_790_000_000_000;

/// An app whose agents have no accounts yet, at [`NOW`].
fn app() -> Cagents {
    let mut app = context_inspector_test_app(false);
    app.account_ui.now_ms = NOW;
    assert_eq!(app.popup_accounts().count(), 0);
    app
}

/// Gives `provider` an account with `used` of its session gone.
fn account(app: &mut Cagents, provider: Provider, key: u128, used: f32) -> AccountId {
    let id = app.account_ui.add_managed_fixture(provider, key);
    app.account_ui.set_session_usage_fixture(&id, Some(used));
    id
}

/// Opens a chat on `id`'s account, in front.
fn chat_on(app: &mut Cagents, id: &AccountId) -> CardId {
    let account = app.account_ui.account(id).unwrap().account.clone();
    let session = crate::chat::fresh_session(
        account.provider,
        crate::model::TerminalId::new(),
        "/w".into(),
        &account,
    )
    .unwrap();
    let known: Vec<CardId> = app.workspace.order().collect();
    drop(app.insert_chat_card(session, None, None));
    let card = app
        .workspace
        .order()
        .find(|card| !known.contains(card))
        .expect("the chat's pane");
    let _ = app.workspace.focus(card);
    app.note_agent_in_front();
    card
}

fn named(app: &Cagents) -> (Option<AccountId>, Vec<AccountId>) {
    let BarAccounts { current, low } = app.bar_accounts();
    (
        current.map(|account| account.id.clone()),
        low.into_iter().map(|account| account.id.clone()).collect(),
    )
}

/// The bar's control as a screen reader hears it, at `width`.
fn spoken(app: &Cagents, width: f32) -> Option<String> {
    controls(app.status_bar_accounts(), width)
        .into_iter()
        .find(|label| label.starts_with("Accounts"))
}

fn controls(element: Element<'_, Message>, width: f32) -> Vec<String> {
    places(element, width)
        .into_iter()
        .map(|(label, ..)| label)
        .collect()
}

/// Each control's label, and where it starts and ends across `width`.
fn places(element: Element<'_, Message>, width: f32) -> Vec<(String, f64, f64)> {
    use iced::advanced::mouse;
    use iced::runtime::{UserInterface, user_interface::Cache};
    let mut renderer = crate::app::tests::headless_renderer();
    let ui = UserInterface::build(
        element,
        iced::Size::new(width, 900.0),
        Cache::new(),
        &mut renderer,
    );
    let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
    tree.root()
        .iter()
        .chain(tree.children())
        .filter_map(|node| {
            let node = node.node();
            let (from, to) = node.bounds().map_or((0.0, 0.0), |at| (at.x0, at.x1));
            Some((node.label()?.to_owned(), from, to))
        })
        .collect()
}

#[test]
fn the_bar_names_the_account_of_the_chat_in_front_and_when_it_resets() {
    let mut app = app();
    let id = account(&mut app, Provider::Claude, 1, 0.85);
    chat_on(&mut app, &id);
    assert_eq!(named(&app), (Some(id.clone()), Vec::new()));
    let segment = app.segment(app.account_ui.account(&id).unwrap(), true, NOW);
    assert_eq!(segment.agent, Some(Provider::Claude.label()));
    assert_eq!(segment.figures.len(), 1);
    assert_eq!(segment.figures[0].words(), "15% left · resets in 1h 00m");
    let heard = spoken(&app, 900.0).unwrap();
    assert!(heard.contains("15% left · resets in 1h 00m"), "{heard}");
}

/// An account with plenty left is no news, unless the reader chose its
/// figures for the bar.
#[test]
fn an_account_with_plenty_left_is_in_the_bar_only_where_the_reader_put_it() {
    let mut app = app();
    let id = account(&mut app, Provider::Claude, 1, 0.41);
    chat_on(&mut app, &id);
    assert_eq!(named(&app), (None, Vec::new()));
    assert_eq!(spoken(&app, 900.0).as_deref(), Some("Accounts"));
    let rows = |app: &mut Cagents, rows| {
        app.settings
            .usage_preview_rows
            .insert(Provider::Claude.executable().to_owned(), rows);
    };
    rows(&mut app, vec!["window:session".into()]);
    assert_eq!(named(&app), (Some(id), Vec::new()));
    let heard = spoken(&app, 900.0).unwrap();
    assert!(heard.contains("59% left"), "{heard}");
    rows(&mut app, Vec::new());
    assert_eq!(named(&app), (None, Vec::new()));
}

/// A live chat in front on `id`'s account, in a window wide enough for its
/// composer to name that.
fn live_chat_on(app: &mut Cagents, card: CardId, id: &AccountId) {
    let account = app.account_ui.account(id).unwrap().account.clone();
    let session = crate::chat::fresh_session(
        account.provider,
        crate::model::TerminalId::new(),
        "/w".into(),
        &account,
    )
    .unwrap();
    runtime(app, card).session.launch.recipe = session.launch.recipe;
    let _ = app.workspace.resize_viewport(1_200.0);
    let _ = app.workspace.focus(card);
    app.note_agent_in_front();
    assert_eq!(
        app.workspace.visibility(card),
        Some(VisibilityClass::Visible)
    );
}

fn runtime(app: &mut Cagents, card: CardId) -> &mut crate::app::chat_ui::Runtime {
    match app.cards.get_mut(&card) {
        Some(CardRuntime::Chat(runtime)) => runtime,
        _ => panic!("a chat"),
    }
}

/// The line above a chat's composer says that its account is out, so the bar
/// doesn't. Every account the line doesn't speak for stays in the bar, and
/// the popup lists them all.
#[test]
fn an_account_a_chat_in_view_says_is_out_is_not_in_the_bar_too() {
    let mut app = app();
    let card = crate::app::chat_ui::tests::live_chat_for_provider(&mut app, Provider::Claude, None);
    let front = account(&mut app, Provider::Claude, 1, 1.0);
    let other = account(&mut app, Provider::Claude, 2, 1.0);
    let codex = account(&mut app, Provider::Codex, 3, 1.0);
    chat_on(&mut app, &other);
    chat_on(&mut app, &codex);
    live_chat_on(&mut app, card, &front);
    let listed = |app: &Cagents| {
        let mut low = named(app).1;
        low.sort_by_key(|id| *id != other);
        (named(app).0, low)
    };
    assert_eq!(
        listed(&app),
        (Some(front.clone()), vec![other.clone(), codex.clone()]),
        "nothing else says it"
    );
    runtime(&mut app, card).wait_for_usage_for_test(SaidOut::Own);
    assert_eq!(listed(&app), (None, vec![other.clone(), codex.clone()]));
    runtime(&mut app, card).wait_for_usage_for_test(SaidOut::Every);
    assert_eq!(listed(&app), (None, vec![codex]));
    assert!(
        app.low_accounts_in_use()
            .iter()
            .any(|account| account.id == front)
    );
    // Put there by the reader, it stays.
    app.settings.usage_preview_rows.insert(
        Provider::Claude.executable().to_owned(),
        vec!["window:session".into()],
    );
    assert_eq!(named(&app).0, Some(front));
}

/// The composer names the account of the chat in view, so the bar right
/// below names its agent and what is left.
#[test]
fn the_bar_leaves_out_an_address_the_composer_shows() {
    let mut app = app();
    let card = crate::app::chat_ui::tests::live_chat_for_provider(&mut app, Provider::Claude, None);
    let id = account(&mut app, Provider::Claude, 1, 0.9);
    live_chat_on(&mut app, card, &id);
    let name = app
        .account_ui
        .display_name(app.account_ui.account(&id).unwrap());
    let heard = spoken(&app, 1_500.0).unwrap();
    let agent = Provider::Claude.label();
    assert_eq!(
        heard,
        format!("Accounts: {agent} 10% left · resets in 1h 00m")
    );
    app.settings.composer_status_bar.account = false;
    let heard = spoken(&app, 1_500.0).unwrap();
    assert!(heard.contains(&name), "{heard}");
}

/// Shows `cards` side by side, each wide enough for its composer to name its
/// account.
fn side_by_side(app: &mut Cagents, cards: [CardId; 2]) {
    let half = crate::workspace::CardWidth::fraction(0.5).unwrap();
    for card in cards {
        let _ = app.workspace.set_card_width(card, half).unwrap();
    }
    let _ = app.workspace.resize_viewport(2_000.0);
    for card in cards {
        assert_eq!(
            app.workspace.visibility(card),
            Some(VisibilityClass::Visible)
        );
        assert!(app.composer_names_account(card));
    }
}

/// With two accounts of one agent in view, its name alone could mean either,
/// so the bar keeps the address: of the one beside the chat in front, and of
/// the one in front.
#[test]
fn the_bar_keeps_an_address_where_two_accounts_of_an_agent_are_in_view() {
    for front_is_out in [true, false] {
        let mut app = app();
        let card =
            crate::app::chat_ui::tests::live_chat_for_provider(&mut app, Provider::Claude, None);
        let (front_used, beside_used) = if front_is_out { (1.0, 0.9) } else { (0.9, 0.1) };
        let front = account(&mut app, Provider::Claude, 1, front_used);
        let beside = account(&mut app, Provider::Claude, 2, beside_used);
        let beside_card = chat_on(&mut app, &beside);
        live_chat_on(&mut app, card, &front);
        side_by_side(&mut app, [card, beside_card]);
        let told = if front_is_out {
            runtime(&mut app, card).wait_for_usage_for_test(SaidOut::Own);
            assert_eq!(named(&app), (None, vec![beside.clone()]));
            beside
        } else {
            assert_eq!(named(&app), (Some(front.clone()), Vec::new()));
            front
        };
        let name = app
            .account_ui
            .display_name(app.account_ui.account(&told).unwrap());
        let heard = spoken(&app, 1_500.0).unwrap();
        assert!(heard.contains(&name), "{heard}");
    }
}

/// A split pane's composer may have no room for the account's name, so the
/// bar keeps the address there.
#[test]
fn the_bar_keeps_an_address_a_narrow_composer_may_leave_out() {
    let mut app = app();
    let card = crate::app::chat_ui::tests::live_chat_for_provider(&mut app, Provider::Claude, None);
    let id = account(&mut app, Provider::Claude, 1, 0.9);
    live_chat_on(&mut app, card, &id);
    let full = crate::workspace::CardWidth::fraction(1.0).unwrap();
    let _ = app.workspace.set_card_width(card, full).unwrap();
    let name = app
        .account_ui
        .display_name(app.account_ui.account(&id).unwrap());
    for (width, kept) in [(500.0, true), (900.0, false)] {
        let _ = app.workspace.resize_viewport(width);
        let heard = spoken(&app, 1_500.0).unwrap();
        assert_eq!(heard.contains(&name), kept, "at {width}: {heard}");
    }
}

/// The bar shows the limit that will stop the agent first, with that same
/// limit's reset, never the percentage of one with the reset of the other.
#[test]
fn the_figure_and_the_reset_are_of_the_same_limit() {
    let mut app = app();
    let id = account(&mut app, Provider::Claude, 1, 0.1);
    chat_on(&mut app, &id);
    let account = app.account_ui.account_mut(&id).unwrap();
    let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
    snapshot.windows.push(UsageWindow {
        key: "weekly".into(),
        kind: account::WindowKind::Weekly,
        label: "Weekly".into(),
        used: 0.6,
        resets_at: Some(unix_seconds(NOW) + 2 * 86_400),
        span_secs: Some(7 * 86_400),
        binding: false,
    });
    let account = app.account_ui.account(&id).unwrap();
    let segment = app.segment(account, true, NOW);
    assert_eq!(segment.figures[0].text, "40% left");
    let when = segment.figures[0].when.clone().unwrap();
    assert!(when.starts_with("resets in 2d"), "{when}");
    // Both are in what the pointer shows.
    let tip = app.account_tip(account, NOW).plain();
    assert!(tip.contains("Weekly: 40% left"), "{tip}");
    assert!(tip.contains("5-hour: 90% left"), "{tip}");
}

#[test]
fn another_account_is_named_only_while_it_is_in_use_and_nearly_out() {
    let mut app = app();
    let front = account(&mut app, Provider::Claude, 1, 0.41);
    let other = account(&mut app, Provider::Claude, 2, 0.85);
    let idle = account(&mut app, Provider::Claude, 3, 0.97);
    let front_card = chat_on(&mut app, &front);
    // Nothing runs on the other two, and new chats start elsewhere.
    let default = app.account_ui.account(&front).unwrap().account.clone();
    app.choose_accounts_for_test(|registry| registry.set_default(&default));
    assert_eq!(named(&app), (None, Vec::new()));
    chat_on(&mut app, &other);
    assert_eq!(named(&app), (Some(other.clone()), Vec::new()));
    let _ = app.workspace.focus(front_card);
    app.note_agent_in_front();
    assert_eq!(named(&app), (None, vec![other.clone()]));
    // The one with the least left comes first, and one that is out before
    // any that is low.
    chat_on(&mut app, &idle);
    let _ = app.workspace.focus(front_card);
    app.note_agent_in_front();
    assert_eq!(named(&app).1, [idle.clone(), other.clone()]);
    app.account_ui.set_session_usage_fixture(&other, Some(1.0));
    assert_eq!(named(&app).1, [other, idle]);
    let heard = spoken(&app, 1_500.0).unwrap();
    assert!(heard.contains("Out of usage until "), "{heard}");
    assert!(heard.ends_with("1 more running low"), "{heard}");
}

/// Two homes signed in as one person draw on one allowance, so the bar
/// doesn't warn of it twice.
#[test]
fn one_login_in_two_homes_is_named_once() {
    let mut app = app();
    let one = account(&mut app, Provider::Claude, 1, 0.9);
    let two = account(&mut app, Provider::Claude, 2, 0.9);
    for id in [&one, &two] {
        app.account_ui
            .account_mut(id)
            .unwrap()
            .usage_for_test()
            .identity = Some(Identity {
            email: Some("one@example.test".into()),
            organization: None,
            plan: None,
            disputed_by: None,
        });
    }
    chat_on(&mut app, &one);
    chat_on(&mut app, &two);
    assert_eq!(named(&app), (Some(two), Vec::new()));
}

#[test]
fn the_bar_keeps_the_last_agents_account_while_another_kind_of_pane_is_in_front() {
    let mut app = app();
    let first = account(&mut app, Provider::Claude, 1, 0.41);
    let second = account(&mut app, Provider::Codex, 2, 0.9);
    chat_on(&mut app, &first);
    let last = chat_on(&mut app, &second);
    drop(app.update(Message::AccountUi(Action::OpenPane)));
    let pane = app.utility_card(&CardKind::Accounts).unwrap();
    let _ = app.workspace.focus(pane);
    app.note_agent_in_front();
    assert_eq!(named(&app).0, Some(second));
    assert_eq!(app.input_focus.recent_agents.first(), Some(&last));
}

/// A value nobody reported takes no room: the account's name stands alone.
#[test]
fn an_account_with_no_figures_is_named_without_one() {
    let mut app = app();
    let id = account(&mut app, Provider::Claude, 1, 0.41);
    app.account_ui.set_session_usage_fixture(&id, None);
    chat_on(&mut app, &id);
    let segment = app.segment(app.account_ui.account(&id).unwrap(), true, NOW);
    assert!(segment.figures.is_empty());
    app.settings.usage_preview_rows.insert(
        Provider::Claude.executable().to_owned(),
        vec!["window:session".into()],
    );
    let heard = spoken(&app, 900.0).unwrap();
    assert!(heard.starts_with("Accounts: "), "{heard}");
    assert!(!heard.contains("Checking"), "{heard}");
}

#[test]
fn with_no_agent_in_front_the_bar_names_only_an_account_that_is_low() {
    let mut app = app();
    assert_eq!(spoken(&app, 900.0), None, "no account, no control");
    let id = account(&mut app, Provider::Codex, 1, 0.2);
    assert_eq!(spoken(&app, 900.0).as_deref(), Some("Accounts"));
    // One that nothing runs on is no warning.
    account(&mut app, Provider::Claude, 2, 0.97);
    assert_eq!(named(&app), (None, Vec::new()));
    assert_eq!(spoken(&app, 900.0).as_deref(), Some("Accounts"));
    // New chats start on it, so it matters though none is open.
    let default = app.account_ui.account(&id).unwrap().account.clone();
    app.choose_accounts_for_test(|registry| registry.set_default(&default));
    app.account_ui.set_session_usage_fixture(&id, Some(0.9));
    assert_eq!(named(&app), (None, vec![id]));
}

/// An account that is nearly out shows even where the reader chose to see
/// something else in the bar.
#[test]
fn a_choice_of_rows_never_hides_that_the_account_is_nearly_out() {
    let mut app = app();
    let id = account(&mut app, Provider::Claude, 1, 0.41);
    app.settings
        .usage_preview_rows
        .insert(Provider::Claude.executable().to_owned(), Vec::new());
    let figures = |app: &Cagents| {
        app.segment(app.account_ui.account(&id).unwrap(), true, NOW)
            .figures
            .iter()
            .map(|figure| figure.words().into_owned())
            .collect::<Vec<_>>()
    };
    assert!(figures(&app).is_empty(), "they chose none");
    app.account_ui.set_session_usage_fixture(&id, Some(0.9));
    assert_eq!(figures(&app), ["5-hour: 10% left · resets in 1h 00m"]);
    app.account_ui.set_session_usage_fixture(&id, Some(1.0));
    let out = figures(&app);
    assert_eq!(out.len(), 1);
    assert!(out[0].starts_with("Out of usage until "), "{out:?}");
}

/// The popup lists the accounts that are nearly out first, wherever their
/// agents come, and every other one once under its agent.
#[test]
fn the_popup_lists_the_low_accounts_first() {
    let mut app = app();
    let fine = account(&mut app, Provider::Claude, 1, 0.41);
    let low = account(&mut app, Provider::Codex, 2, 0.9);
    chat_on(&mut app, &low);
    chat_on(&mut app, &fine);
    let name = |id: &AccountId| {
        app.account_ui
            .display_name(app.account_ui.account(id).unwrap())
    };
    let labels = controls(app.account_popover_content(), 360.0);
    let at = |id: &AccountId| {
        let name = name(id);
        let rows: Vec<_> = labels
            .iter()
            .enumerate()
            .filter(|(_, label)| label.contains(&format!("{name}, ")))
            .collect();
        assert_eq!(rows.len(), 1, "{labels:?}");
        rows[0]
    };
    let (low_at, low_row) = at(&low);
    let (fine_at, fine_row) = at(&fine);
    assert!(low_at < fine_at, "{labels:?}");
    assert!(low_row.contains("10% left"), "{low_row}");
    assert!(fine_row.contains("this chat"), "{fine_row}");
}

/// "Running low" and the status bar go by the week of the main models only
/// (or signed out), never because a shorter limit is next to its end or used
/// up, and never because a special allowance ran out. Where an account is in
/// the bar anyway (because the reader chose rows for its provider or its main
/// week is low), the shorter limit adds its warning words beside the week.
#[test]
fn running_low_and_the_bar_follow_main_week_only_never_shorter_or_special_allowances() {
    let mut app = app();
    let now = unix_seconds(NOW);
    let agy_win =
        |pool: &str, bucket: &str, period: &str, used: f32, span: u64, reset_in: i64| UsageWindow {
            key: format!("agy:{pool}:{bucket}"),
            kind: account::WindowKind::Scoped,
            label: format!("{pool} · {period}"),
            used,
            resets_at: Some(now + reset_in),
            span_secs: Some(span),
            binding: false,
        };
    const H5: u64 = 5 * 3_600;
    const W7: u64 = 7 * 86_400;
    let set_agy = |app: &mut Cagents, id: &AccountId, g_week: f32, g_5h: f32, tp_week: f32| {
        let mut snapshot = UsageSnapshot::state(UsageStatus::Warning, "", NOW);
        snapshot.detail = None;
        snapshot.windows = vec![
            agy_win("Gemini Models", "gemini-5h", "5-hour", g_5h, H5, 55 * 60),
            agy_win(
                "Gemini Models",
                "gemini-weekly",
                "Weekly",
                g_week,
                W7,
                6 * 86_400,
            ),
            agy_win(
                "Claude and GPT models",
                "3p-weekly",
                "Weekly",
                tp_week,
                W7,
                6 * 86_400,
            ),
        ];
        app.account_ui
            .account_mut(id)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(snapshot);
    };

    // Account 1: 3p Weekly is 0% left, Gemini Weekly is 31% left, Gemini 5h is 20% left.
    let tp_out = app
        .account_ui
        .add_managed_fixture(Provider::Antigravity, 11);
    set_agy(&mut app, &tp_out, 0.69, 0.80, 1.0);
    // Account 2: Gemini Weekly 54% left, Gemini 5h 6% left (> BUDGET_CRITICAL).
    let low_5h = app
        .account_ui
        .add_managed_fixture(Provider::Antigravity, 12);
    set_agy(&mut app, &low_5h, 0.46, 0.94, 0.10);
    // Account 3: Claude account with 62% week left and Session 0% out (Limited).
    let session_out = app.account_ui.add_managed_fixture(Provider::Claude, 13);
    {
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", NOW);
        snapshot.detail = None;
        snapshot.windows = vec![
            UsageWindow {
                key: "session".into(),
                kind: account::WindowKind::Session,
                label: "Session".into(),
                used: 1.0,
                resets_at: Some(now + 90 * 60),
                span_secs: Some(H5),
                binding: true,
            },
            UsageWindow {
                key: "weekly".into(),
                kind: account::WindowKind::Weekly,
                label: "Weekly".into(),
                used: 0.38,
                resets_at: Some(now + 5 * 86_400),
                span_secs: Some(W7),
                binding: false,
            },
        ];
        app.account_ui
            .account_mut(&session_out)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(snapshot);
    }
    chat_on(&mut app, &session_out);
    chat_on(&mut app, &tp_out);
    chat_on(&mut app, &low_5h);

    // None of the three belongs in "Running low" or the status bar: every one
    // has a healthy main week, even though 3p is spent, 5-hour is at 6%, and
    // Claude's session is out.
    assert_eq!(named(&app), (None, Vec::new()));
    assert!(app.low_accounts_in_use().is_empty());

    // Used-up 5-hour with 54% week left still does not put the account in
    // "Running low" or the bar on its own.
    set_agy(&mut app, &low_5h, 0.46, 1.0, 0.10);
    assert_eq!(named(&app), (None, Vec::new()));
    assert!(app.low_accounts_in_use().is_empty());

    // Where the segment is drawn anyway, the ring stays at 54% in Current
    // color, and 5-hour colours its own words ("out until …" in destructive
    // ink, or "6% left · 55m" in warning ink).
    set_agy(&mut app, &low_5h, 0.46, 0.94, 0.10);
    let seg = app.segment(app.account_ui.account(&low_5h).unwrap(), false, NOW);
    assert_eq!(seg.figures.len(), 2);
    assert_eq!(seg.figures[0].text, "54% left");
    assert_eq!(seg.figures[0].tone, ChipTone::Current);
    assert_eq!(seg.figures[0].usage_fraction, Some(0.54));
    assert_eq!(seg.figures[1].text, "5-hour: 6% left · 55m");
    assert_eq!(seg.figures[1].tone, ChipTone::Low);
    assert_eq!(seg.figures[1].usage_fraction, None);

    // Calm shorter limit stays out of the bar, even when the user chooses Weekly.
    let calm_seg = app.segment(app.account_ui.account(&tp_out).unwrap(), false, NOW);
    assert_eq!(calm_seg.figures.len(), 1);
    assert_eq!(calm_seg.figures[0].text, "31% left");

    // With checkboxes choosing Weekly, the front chat's account appears in
    // the bar with Weekly plus the warning shorter limit (and does not
    // duplicate it when 5-hour itself is checked).
    app.settings.usage_preview_rows.insert(
        Provider::Antigravity.executable().to_owned(),
        vec!["window:agy:Gemini Models:gemini-weekly".into()],
    );
    assert_eq!(named(&app), (Some(low_5h.clone()), Vec::new()));
    let chosen_seg = app.segment(app.account_ui.account(&low_5h).unwrap(), true, NOW);
    assert_eq!(chosen_seg.figures.len(), 2);
    assert_eq!(chosen_seg.figures[0].text, "Weekly: 54% left");
    assert_eq!(chosen_seg.figures[1].text, "5-hour: 6% left · 55m");
    assert_eq!(chosen_seg.figures[1].usage_fraction, None);

    app.settings.usage_preview_rows.insert(
        Provider::Antigravity.executable().to_owned(),
        vec![
            "window:agy:Gemini Models:gemini-weekly".into(),
            "window:agy:Gemini Models:gemini-5h".into(),
        ],
    );
    let both_chosen = app.segment(app.account_ui.account(&low_5h).unwrap(), true, NOW);
    assert_eq!(both_chosen.figures.len(), 2);
    assert_eq!(both_chosen.figures[0].text, "Weekly: 54% left");
    assert_eq!(both_chosen.figures[1].text, "5-hour: 6% left");

    // An account whose main week actually runs low DOES enter "Running low"
    // and the status bar.
    app.settings.usage_preview_rows.clear();
    let low_week = app
        .account_ui
        .add_managed_fixture(Provider::Antigravity, 14);
    set_agy(&mut app, &low_week, 0.88, 0.20, 0.10);
    chat_on(&mut app, &low_week);
    assert_eq!(named(&app), (Some(low_week.clone()), Vec::new()));
    assert_eq!(
        app.low_accounts_in_use()
            .into_iter()
            .map(|account| account.id.clone())
            .collect::<Vec<_>>(),
        vec![low_week]
    );

    // Used-up 5-hour with 54% week left: ring stays at 54% in Current color,
    // and 5-hour says "out until …" in destructive ink.
    set_agy(&mut app, &low_5h, 0.46, 1.0, 0.10);
    let out_seg = app.segment(app.account_ui.account(&low_5h).unwrap(), false, NOW);
    assert_eq!(out_seg.figures.len(), 2);
    assert_eq!(out_seg.figures[0].usage_fraction, Some(0.54));
    assert_eq!(out_seg.figures[0].tone, ChipTone::Current);
    assert!(
        out_seg.figures[1].text.starts_with("5-hour: out until "),
        "{}",
        out_seg.figures[1].text
    );
    assert_eq!(out_seg.figures[1].tone, ChipTone::Exhausted);
    assert_eq!(out_seg.figures[1].usage_fraction, None);
}

/// CPU, memory and disk stay in the bar from 1200 pixels of window up,
/// however long the accounts' names are: the accounts say less instead. In a
/// narrower window only a high figure stays. The device control is whole at
/// every width a window can have.
#[test]
fn the_devices_figures_stay_in_the_bar_from_1200_pixels_up() {
    use crate::app::device_load_ui::DeviceLoad;
    use crate::device_stats::{Cpu, DeviceStats, Disk, Memory};

    let mut app = app();
    let front = account(&mut app, Provider::Claude, 1, 0.85);
    let low = account(&mut app, Provider::Codex, 2, 0.9);
    for id in [&front, &low] {
        let account = app.account_ui.account(id).unwrap().account.clone();
        let name = "a-very-long-login-name-for-one-person@a-long-domain.example.test";
        app.choose_accounts_for_test(|registry| registry.set_label(&account, Some(name.into())));
    }
    chat_on(&mut app, &low);
    chat_on(&mut app, &front);
    let reading = |disk| {
        DeviceLoad::Live(DeviceStats {
            cpu: Some(Cpu {
                percent: 9,
                cores: 16,
                load_centi: 190,
            }),
            memory: Some(Memory {
                used: 40,
                total: 100,
                swap_used: 0,
                swap_total: 0,
            }),
            disk: Some(Disk {
                used: disk,
                total: 100,
            }),
        })
    };
    // Where a control starts and ends in the bar of a window this wide.
    let place = |app: &mut Cagents, width: f32, starts: &str| {
        app.window_geometry.width = width;
        places(app.status_bar().unwrap(), width)
            .into_iter()
            .find(|(label, ..)| label.contains(starts))
            .map(|(_, from, to)| (from, to))
    };
    for (disk, narrow) in [(25, false), (92, true)] {
        app.device_ui.load.set(reading(disk));
        for width in [900.0, 1_199.0, 1_200.0, 1_440.0, 2_560.0] {
            let accounts = place(&mut app, width, "Accounts: ").expect("the accounts");
            let load = place(&mut app, width, "CPU: 9%");
            let device = place(&mut app, width, "Device: ").expect("the device control");
            assert!(accounts.0 >= 0.0, "{width}: {accounts:?}");
            assert!(device.1 <= f64::from(width), "{width}: {device:?}");
            assert_eq!(load.is_some(), narrow || width >= 1_200.0, "{width}");
            if let Some(load) = load {
                assert!(accounts.1 <= load.0, "{width}: {accounts:?} {load:?}");
                assert!(load.1 <= device.0, "{width}: {load:?} {device:?}");
            } else {
                assert!(accounts.1 <= device.0, "{width}: {accounts:?} {device:?}");
            }
        }
        // All three from 1200 pixels, and below it the high one alone.
        let mut wide = |width| {
            let (from, to) = place(&mut app, width, "CPU: 9%").unwrap_or_default();
            to - from
        };
        assert!((wide(1_200.0) - wide(2_560.0)).abs() < 1.0);
        assert!(wide(1_199.0) < wide(1_200.0) / 2.0);
    }
}

/// Accounts popup & details clarity:
/// - "5-hour" is used everywhere people read it (never "Session").
/// - Provider names are not repeated under a provider heading or in details.
/// - The list never shows "Linked account" or competing "Default" / "Used for
///   new chats" tags; details explain linked folders and bar pinning.
#[test]
fn popup_and_details_stay_clear_about_names_5h_labels_tags_and_bar_pinning() {
    let mut app = app();
    let now = unix_seconds(NOW);
    let dir = tempfile::tempdir().unwrap();
    let agy_home = dir.path().join("agy-account-1");
    std::fs::create_dir_all(&agy_home).unwrap();
    let mut registry = app.account_ui.registry.clone();
    let linked_key = registry
        .link(
            Provider::Antigravity,
            uuid::Uuid::new_v4(),
            agy_home.clone(),
            None,
            None,
            0,
        )
        .unwrap();
    app.account_ui.set_registry(registry);
    let agy_system = Account::system(Provider::Antigravity).id();
    let agy_linked = Account::linked(Provider::Antigravity, linked_key, agy_home).id();
    for id in [&agy_system, &agy_linked] {
        let state = app.account_ui.account_mut(id).unwrap();
        state.usage_for_test().present = true;
        let mut snap = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
        snap.windows = vec![
            UsageWindow {
                key: "agy:Gemini Models:gemini-weekly".into(),
                kind: account::WindowKind::Scoped,
                label: "Gemini Models · Weekly".into(),
                used: 0.69,
                resets_at: Some(now + 6 * 86_400),
                span_secs: Some(7 * 86_400),
                binding: false,
            },
            UsageWindow {
                key: "agy:Gemini Models:gemini-5h".into(),
                kind: account::WindowKind::Scoped,
                label: "Gemini Models · 5-hour".into(),
                used: 0.25,
                resets_at: Some(now + 3 * 3_600),
                span_secs: Some(5 * 3_600),
                binding: false,
            },
        ];
        state.usage_for_test().snapshot = Some(snap);
    }

    // Two Claude accounts: default is out on its 5-hour limit, fallback takes
    // new chats.
    let claude_default = account(&mut app, Provider::Claude, 21, 1.0);
    let claude_other = account(&mut app, Provider::Claude, 22, 0.2);
    for (id, week_used, sess_used, status) in [
        (&claude_default, 0.38, 1.0, UsageStatus::Limited),
        (&claude_other, 0.52, 0.2, UsageStatus::Ok),
    ] {
        let snap = app
            .account_ui
            .account_mut(id)
            .unwrap()
            .usage_for_test()
            .snapshot
            .as_mut()
            .unwrap();
        snap.status = status;
        snap.windows[0].used = sess_used;
        snap.windows.push(UsageWindow {
            key: "weekly".into(),
            kind: account::WindowKind::Weekly,
            label: "Weekly".into(),
            used: week_used,
            resets_at: Some(now + 5 * 86_400),
            span_secs: Some(7 * 86_400),
            binding: false,
        });
    }
    let default_acc = app
        .account_ui
        .account(&claude_default)
        .unwrap()
        .account
        .clone();
    app.choose_accounts_for_test(|registry| registry.set_default(&default_acc));

    // Short names drop the repeated provider prefix under provider headings.
    assert_eq!(
        app.account_ui
            .short_name(app.account_ui.account(&agy_system).unwrap()),
        "Own login"
    );
    assert_eq!(
        app.account_ui
            .short_name(app.account_ui.account(&agy_linked).unwrap()),
        "agy-account-1"
    );

    // Popup list: unified "5-hour" (never "Session"), no repeated provider
    // name, no "Linked account", no competing "Default" / "Used for new chats".
    let list_labels = controls(app.account_popover_content(), 360.0);
    assert!(
        list_labels.iter().any(|l| l.starts_with("agy-account-1, ")),
        "{list_labels:?}"
    );
    assert!(
        list_labels.iter().any(|l| l.starts_with("Own login, ")),
        "{list_labels:?}"
    );
    assert!(
        list_labels.iter().any(|l| l.contains("5-hour: out until ")),
        "{list_labels:?}"
    );
    assert!(
        list_labels.iter().all(|l| !l.contains("Session:")
            && !l.contains("Linked account")
            && !l.contains("Antigravity · agy-account-1")
            && !l.contains("Antigravity's own login")
            && !l.contains("Default")
            && !l.contains("Used for new chats")),
        "{list_labels:?}"
    );
    assert_eq!(
        list_labels
            .iter()
            .filter(|l| l.contains(", New chats"))
            .count(),
        1,
        "only the single account next chats use carries New chats: {list_labels:?}"
    );

    // Account details: collapsed by default (no per-meter checkboxes), reveals
    // status-bar checkboxes on ToggleBarChoices, and names the linked folder.
    let agy_acc = app.account_ui.account(&agy_linked).unwrap();
    assert!(app.account_details_origin(agy_acc).is_some_and(|origin| {
        origin.starts_with("Linked folder: ") && origin.contains("agy-account-1")
    }));
    let checkboxes = |element: Element<'_, Message>| -> Vec<String> {
        use iced::advanced::mouse;
        use iced::runtime::{UserInterface, user_interface::Cache};
        let mut renderer = crate::app::tests::headless_renderer();
        let ui = UserInterface::build(
            element,
            iced::Size::new(360.0, 900.0),
            Cache::new(),
            &mut renderer,
        );
        let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
        tree.root()
            .iter()
            .chain(tree.children())
            .filter(|node| node.node().role() == iced_accessibility::accesskit::Role::CheckBox)
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect()
    };
    let collapsed = controls(
        app.account_popover_body(app.account_popover_details(agy_acc)),
        360.0,
    );
    assert!(
        collapsed
            .iter()
            .any(|l| l == "Choose which limits show in the status bar"),
        "{collapsed:?}"
    );
    let collapsed_boxes =
        checkboxes(app.account_popover_body(app.account_popover_details(agy_acc)));
    assert!(
        collapsed_boxes.is_empty(),
        "checkboxes stay tucked inside Status bar until expanded: {collapsed_boxes:?}"
    );
    let _ = app.update_account_ui(Action::ToggleBarChoices);
    let agy_acc = app.account_ui.account(&agy_linked).unwrap();
    let expanded_labels = controls(
        app.account_popover_body(app.account_popover_details(agy_acc)),
        360.0,
    );
    assert!(
        expanded_labels
            .iter()
            .any(|l| l == "Hide status bar limit choices"),
        "{expanded_labels:?}"
    );
    let expanded_boxes = checkboxes(app.account_popover_body(app.account_popover_details(agy_acc)));
    assert!(
        expanded_boxes
            .iter()
            .any(|l| l.contains("Gemini Models · Weekly")),
        "{expanded_boxes:?}"
    );
    assert!(
        expanded_boxes
            .iter()
            .any(|l| l.contains("Gemini Models · 5-hour")),
        "{expanded_boxes:?}"
    );
}
