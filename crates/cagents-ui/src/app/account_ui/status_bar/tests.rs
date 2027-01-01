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

fn named(app: &Cagents) -> (Vec<AccountId>, Vec<AccountId>) {
    let BarAccounts { previews, low } = app.bar_accounts();
    (
        previews
            .into_iter()
            .map(|account| account.id.clone())
            .collect(),
        low.into_iter().map(|account| account.id.clone()).collect(),
    )
}

/// Gives `provider` an account with a main weekly window and a 5-hour window.
fn weekly_account(
    app: &mut Cagents,
    provider: Provider,
    key: u128,
    week_used: f32,
    five_hour_used: f32,
) -> AccountId {
    let id = app.account_ui.add_managed_fixture(provider, key);
    let now = unix_seconds(NOW);
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
    snapshot.detail = None;
    snapshot.windows = match provider {
        Provider::Antigravity => vec![
            UsageWindow {
                key: "agy:Gemini Models:gemini-5h".into(),
                kind: account::WindowKind::Scoped,
                label: "Gemini Models · 5-hour".into(),
                used: five_hour_used,
                resets_at: Some(now + 55 * 60),
                span_secs: Some(5 * 3_600),
                binding: false,
            },
            UsageWindow {
                key: "agy:Gemini Models:gemini-weekly".into(),
                kind: account::WindowKind::Scoped,
                label: "Gemini Models · Weekly".into(),
                used: week_used,
                resets_at: Some(now + 2 * 86_400),
                span_secs: Some(7 * 86_400),
                binding: false,
            },
        ],
        _ => vec![
            UsageWindow {
                key: "session".into(),
                kind: account::WindowKind::Session,
                label: "Session".into(),
                used: five_hour_used,
                resets_at: Some(now + 2 * 3_600),
                span_secs: Some(5 * 3_600),
                binding: false,
            },
            UsageWindow {
                key: "weekly".into(),
                kind: account::WindowKind::Weekly,
                label: "Weekly".into(),
                used: week_used,
                resets_at: Some(now + 5 * 86_400),
                span_secs: Some(7 * 86_400),
                binding: false,
            },
        ],
    };
    snapshot.refresh_status(false, false);
    let state = app.account_ui.account_mut(&id).unwrap();
    state.usage_for_test().present = true;
    state.usage_for_test().snapshot = Some(snapshot);
    id
}

/// Whether `label` is one of the bar's account controls: the icon, or a
/// segment, which says whose figures it shows first.
fn is_account_control(label: &str) -> bool {
    label == "Accounts"
        || Account::REPORTED
            .iter()
            .any(|provider| label.starts_with(provider.label()))
}

/// The bar's account controls as a screen reader hears them in turn, at
/// `width`: the icon, then each segment.
fn spoken(app: &Cagents, width: f32) -> Option<String> {
    let heard: Vec<String> = controls(app.status_bar_accounts(), width)
        .into_iter()
        .filter(|label| is_account_control(label))
        .collect();
    (!heard.is_empty()).then(|| heard.join(", "))
}

/// Each segment's label and tooltip description as AccessKit reports them.
fn spoken_with_tips(app: &Cagents, width: f32) -> Vec<(String, Option<String>)> {
    use iced::advanced::mouse;
    use iced::runtime::{UserInterface, user_interface::Cache};
    let mut renderer = crate::app::tests::headless_renderer();
    let ui = UserInterface::build(
        app.status_bar_accounts(),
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
            let label = node.label()?;
            (label != "Accounts" && is_account_control(label))
                .then(|| (label.to_owned(), node.description().map(str::to_owned)))
        })
        .collect()
}

/// Where the bar's accounts start and end among the controls `nodes`: from
/// the icon to the end of the last segment.
fn accounts_span(nodes: &[(String, f64, f64)]) -> Option<(f64, f64)> {
    let (_, from, icon_end) = nodes.iter().find(|(label, ..)| label == "Accounts")?;
    let to = nodes
        .iter()
        .filter(|(label, ..)| is_account_control(label))
        .map(|(_, _, to)| *to)
        .fold(*icon_end, f64::max);
    Some((*from, to))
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
    assert_eq!(named(&app), (vec![id.clone()], Vec::new()));
    let segment = app.segment(app.account_ui.account(&id).unwrap(), true, NOW);
    assert_eq!(segment.provider, Provider::Claude);
    assert_eq!(segment.name, None);
    assert!(segment.in_front);
    assert!(segment.low);
    assert_eq!(segment.figures.len(), 1);
    assert_eq!(segment.figures[0].words(), "15% left · resets in 1h 00m");
    let heard = spoken(&app, 900.0).unwrap();
    let claude = Provider::Claude.label();
    assert_eq!(
        heard,
        format!("Accounts, {claude} 15% left · resets in 1h 00m")
    );
}

/// By default, an enabled agent with figures always has a quiet preview in the
/// bar (with no name and no reset time while healthy). Chosen rows replace the
/// default week; an explicitly empty list means "Only when low".
#[test]
fn a_healthy_account_is_shown_by_default_and_hidden_when_only_when_low_is_chosen() {
    let mut app = app();
    let id = weekly_account(&mut app, Provider::Claude, 1, 0.41, 0.20);
    chat_on(&mut app, &id);
    assert_eq!(named(&app), (vec![id.clone()], Vec::new()));
    let heard = spoken(&app, 900.0).unwrap();
    let claude = Provider::Claude.label();
    assert_eq!(heard, format!("Accounts, {claude} 59% left"));
    assert!(!heard.contains("resets in"), "{heard}");

    let rows = |app: &mut Cagents, rows| {
        app.settings
            .usage_preview_rows
            .insert(Provider::Claude.executable().to_owned(), rows);
    };
    rows(&mut app, vec!["window:session".into()]);
    assert_eq!(named(&app), (vec![id.clone()], Vec::new()));
    let heard = spoken(&app, 900.0).unwrap();
    assert!(heard.contains("5-hour: 80% left"), "{heard}");

    // An empty list chosen on purpose means "Only when low".
    rows(&mut app, Vec::new());
    assert_eq!(named(&app), (Vec::new(), Vec::new()));
    assert_eq!(spoken(&app, 900.0).as_deref(), Some("Accounts"));

    // A warning 5-hour limit still does not bring an "Only when low" account
    // into the bar.
    let now = unix_seconds(NOW);
    app.account_ui
        .account_mut(&id)
        .unwrap()
        .usage_for_test()
        .snapshot
        .as_mut()
        .unwrap()
        .windows[0]
        .used = 0.96;
    assert_eq!(named(&app), (Vec::new(), Vec::new()));
    assert_eq!(spoken(&app, 900.0).as_deref(), Some("Accounts"));

    // Once its main week actually runs low, it appears in the second part
    // with its warning figure and reset time.
    let snapshot = app
        .account_ui
        .account_mut(&id)
        .unwrap()
        .usage_for_test()
        .snapshot
        .as_mut()
        .unwrap();
    snapshot.windows[1].used = 0.88;
    snapshot.windows[1].resets_at = Some(now + 2 * 86_400);
    snapshot.refresh_status(false, false);
    assert_eq!(named(&app), (Vec::new(), vec![id]));
    let heard = spoken(&app, 900.0).unwrap();
    assert!(heard.contains("12% left · resets in 2d"), "{heard}");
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

/// A preview never disappears when a chat in view says it is out; `not_said_out`
/// applies only to the second part (extra low accounts after the previews).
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
    assert_eq!(
        named(&app),
        (vec![front.clone(), codex.clone()], vec![other.clone()]),
        "nothing else says it"
    );
    // A preview never disappears, even when the chat above says its own or
    // every account of its provider is out.
    runtime(&mut app, card).wait_for_usage_for_test(SaidOut::Own);
    assert_eq!(
        named(&app),
        (vec![front.clone(), codex.clone()], vec![other.clone()])
    );
    runtime(&mut app, card).wait_for_usage_for_test(SaidOut::Every);
    assert_eq!(
        named(&app),
        (vec![front.clone(), codex.clone()], Vec::new()),
        "other Claude account leaves the second part while the preview stays"
    );
    assert!(
        app.low_accounts_in_use()
            .iter()
            .any(|account| account.id == front)
    );
    // With Claude set to "Only when low", both accounts live in the second
    // part and `not_said_out` hides what the chat in view already says.
    app.settings
        .usage_preview_rows
        .insert(Provider::Claude.executable().to_owned(), Vec::new());
    runtime(&mut app, card).wait_for_usage_for_test(SaidOut::Own);
    assert_eq!(named(&app), (vec![codex.clone()], vec![other]));
    runtime(&mut app, card).wait_for_usage_for_test(SaidOut::Every);
    assert_eq!(named(&app), (vec![codex], Vec::new()));
}

/// A lone account of an agent never needs an address in the bar. When an agent
/// has several accounts, the bar omits the front chat's address while the
/// composer shows it, and includes it when the composer does not.
#[test]
fn the_bar_leaves_out_an_address_the_composer_shows() {
    let mut app = app();
    let card = crate::app::chat_ui::tests::live_chat_for_provider(&mut app, Provider::Claude, None);
    let id = account(&mut app, Provider::Claude, 1, 0.9);
    live_chat_on(&mut app, card, &id);
    let name = app
        .account_ui
        .short_name(app.account_ui.account(&id).unwrap());
    let agent = Provider::Claude.label();
    // Only one Claude account: no address even when the composer hides it.
    app.settings.composer_status_bar.account = false;
    assert_eq!(
        spoken(&app, 1_500.0).as_deref(),
        Some(format!("Accounts, {agent} 10% left · resets in 1h 00m").as_str())
    );

    // With a second Claude account, the address appears only when the composer
    // doesn't already name it.
    account(&mut app, Provider::Claude, 2, 0.2);
    let heard = spoken(&app, 1_500.0).unwrap();
    assert!(heard.contains(&name), "{heard}");
    app.settings.composer_status_bar.account = true;
    assert_eq!(
        spoken(&app, 1_500.0).as_deref(),
        Some(format!("Accounts, {agent} 10% left · resets in 1h 00m").as_str())
    );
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
            assert_eq!(named(&app), (vec![front.clone()], vec![beside.clone()]));
            beside
        } else {
            assert_eq!(named(&app), (vec![front.clone()], Vec::new()));
            front
        };
        let name = app
            .account_ui
            .short_name(app.account_ui.account(&told).unwrap());
        let heard = spoken(&app, 1_500.0).unwrap();
        assert!(heard.contains(&name), "{heard}");
    }
}

/// A split pane's composer may have no room for the account's name, so the
/// bar keeps the address there when that agent has several accounts.
#[test]
fn the_bar_keeps_an_address_a_narrow_composer_may_leave_out() {
    let mut app = app();
    let card = crate::app::chat_ui::tests::live_chat_for_provider(&mut app, Provider::Claude, None);
    let id = account(&mut app, Provider::Claude, 1, 0.9);
    account(&mut app, Provider::Claude, 2, 0.2);
    live_chat_on(&mut app, card, &id);
    let full = crate::workspace::CardWidth::fraction(1.0).unwrap();
    let _ = app.workspace.set_card_width(card, full).unwrap();
    let name = app
        .account_ui
        .short_name(app.account_ui.account(&id).unwrap());
    for (width, kept) in [(500.0, true), (900.0, false)] {
        let _ = app.workspace.resize_viewport(width);
        let heard = spoken(&app, 1_500.0).unwrap();
        assert_eq!(heard.contains(&name), kept, "at {width}: {heard}");
    }
}

/// The bar shows the limit that will stop the agent first, with that same
/// limit's reset in tooltips (and in the bar only when low), never the
/// percentage of one with the reset of the other.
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
    // Healthy preview leaves out the reset time in the bar itself.
    assert_eq!(
        spoken(&app, 900.0).as_deref(),
        Some(format!("Accounts, {} 40% left", Provider::Claude.label()).as_str())
    );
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
    assert_eq!(named(&app), (vec![front.clone()], Vec::new()));
    chat_on(&mut app, &other);
    assert_eq!(named(&app), (vec![other.clone()], Vec::new()));
    let _ = app.workspace.focus(front_card);
    app.note_agent_in_front();
    assert_eq!(named(&app), (vec![front.clone()], vec![other.clone()]));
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
    assert_eq!(named(&app), (vec![two], Vec::new()));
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
    assert_eq!(named(&app), (vec![first, second.clone()], Vec::new()));
    assert!(
        app.segment(app.account_ui.account(&second).unwrap(), true, NOW)
            .in_front
    );
    assert_eq!(app.input_focus.recent_agents.first(), Some(&last));
}

/// Where no agent has any figure yet, the bar shows the word "Accounts" and
/// never "Checking".
#[test]
fn an_account_with_no_figures_falls_back_to_accounts() {
    let mut app = app();
    let id = account(&mut app, Provider::Claude, 1, 0.41);
    app.account_ui.set_session_usage_fixture(&id, None);
    chat_on(&mut app, &id);
    let segment = app.segment(app.account_ui.account(&id).unwrap(), true, NOW);
    assert!(segment.figures.is_empty());
    assert_eq!(named(&app), (Vec::new(), Vec::new()));
    assert_eq!(spoken(&app, 900.0).as_deref(), Some("Accounts"));
    app.settings.usage_preview_rows.insert(
        Provider::Claude.executable().to_owned(),
        vec!["window:session".into()],
    );
    let heard = spoken(&app, 900.0).unwrap();
    assert_eq!(heard, "Accounts");
    assert!(!heard.contains("Checking"), "{heard}");
}

#[test]
fn with_no_agent_in_front_each_enabled_agent_with_figures_gets_a_preview() {
    let mut app = app();
    assert_eq!(spoken(&app, 900.0), None, "no account, no control");
    let codex = account(&mut app, Provider::Codex, 1, 0.2);
    assert_eq!(named(&app), (vec![codex.clone()], Vec::new()));
    assert_eq!(
        spoken(&app, 900.0).as_deref(),
        Some("Accounts, Codex 80% left")
    );
    let claude = account(&mut app, Provider::Claude, 2, 0.97);
    assert_eq!(
        named(&app),
        (vec![claude.clone(), codex.clone()], Vec::new()),
        "previews follow Account::REPORTED order"
    );
    // Under "Only when low", an unused low account is no warning, while the
    // default account for new chats warns though no chat is open.
    for provider in [Provider::Claude, Provider::Codex] {
        app.settings
            .usage_preview_rows
            .insert(provider.executable().to_owned(), Vec::new());
    }
    assert_eq!(named(&app), (Vec::new(), Vec::new()));
    assert_eq!(spoken(&app, 900.0).as_deref(), Some("Accounts"));
    let default = app.account_ui.account(&codex).unwrap().account.clone();
    app.choose_accounts_for_test(|registry| registry.set_default(&default));
    app.account_ui.set_session_usage_fixture(&codex, Some(0.9));
    assert_eq!(named(&app), (Vec::new(), vec![codex]));
    // Turning Codex off removes its preview and its warning.
    app.settings.usage_preview_rows.clear();
    app.settings.set_uses_provider(Provider::Codex, false);
    app.account_ui.set_turned_off(&app.settings);
    assert_eq!(named(&app), (vec![claude], Vec::new()));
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

/// The list goes by name, whatever each account has left and whether it can
/// take work, under its agent.
#[test]
fn the_popup_lists_accounts_by_name() {
    let mut app = app();
    let out = weekly_account(&mut app, Provider::Claude, 1, 1.0, 0.2);
    let signed_out = weekly_account(&mut app, Provider::Claude, 2, 0.1, 0.1);
    app.account_ui
        .account_mut(&signed_out)
        .unwrap()
        .usage_for_test()
        .snapshot = Some(UsageSnapshot::state(UsageStatus::NeedsLogin, "", NOW));
    let session_out = weekly_account(&mut app, Provider::Claude, 3, 0.3, 1.0);
    let low = weekly_account(&mut app, Provider::Claude, 4, 0.95, 0.2);
    let fine = weekly_account(&mut app, Provider::Claude, 5, 0.41, 0.2);
    let codex = weekly_account(&mut app, Provider::Codex, 6, 1.0, 0.2);
    for (id, name) in [
        (&out, "Cedar"),
        (&signed_out, "birch 10"),
        (&session_out, "Birch 2"),
        (&low, "alder"),
        (&fine, "Dogwood"),
        (&codex, "Alder"),
    ] {
        let account = app.account_ui.account(id).unwrap().account.clone();
        app.choose_accounts_for_test(|registry| registry.set_label(&account, Some(name.into())));
    }
    chat_on(&mut app, &fine);
    let rows: Vec<String> = controls(app.account_popover_content(), 420.0)
        .into_iter()
        .filter(|label| label.contains(", "))
        .filter(|label| !label.starts_with("New chats"))
        .collect();
    let names: Vec<&str> = rows
        .iter()
        .map(|row| row.split_once(", ").unwrap().0)
        .collect();
    assert_eq!(
        names,
        ["alder", "Birch 2", "birch 10", "Cedar", "Dogwood", "Alder"]
    );
    assert!(rows[0].contains("5% left"), "{rows:?}");
    assert!(rows[2].contains("Signed out"), "{rows:?}");
    assert!(rows[3].contains("Out of usage until "), "{rows:?}");
    let labels = controls(app.account_popover_content(), 420.0);
    assert!(labels.contains(&"Manage accounts".to_owned()), "{labels:?}");
    // Its week has plenty left, so the row says which limit is out.
    let said = crate::app::chat_ui::tests::texts(
        app.account_popover_content(),
        iced::Size::new(420.0, 900.0),
    );
    assert!(
        said.contains(&"5-hour limit is out · Weekly: 70% left".to_owned()),
        "{said:?}"
    );

    let now = app.account_ui.now_ms;
    let stopped = |id: &AccountId| {
        app.account_ui
            .stopped(app.account_ui.account(id).unwrap(), now)
            .map(|stopped| (stopped.words, stopped.back))
    };
    assert_eq!(stopped(&low), None);
    assert_eq!(stopped(&out), Some(("Out", Some(NOW + 5 * 86_400_000))));
    assert_eq!(stopped(&signed_out), Some(("Signed out", None)));
    // Its week has plenty left, but nothing runs until the shorter limit
    // resets.
    assert_eq!(
        stopped(&session_out),
        Some(("Out", Some(NOW + 2 * 3_600_000)))
    );
}

/// Where cagents picks each new chat's account, the bar speaks for the one
/// with the most to spare, not the one the registry holds as the default,
/// which it doesn't warn of either.
#[test]
fn the_bar_previews_the_account_with_the_most_to_spare_where_cagents_picks() {
    let mut app = app();
    let first = weekly_account(&mut app, Provider::Claude, 1, 0.97, 0.2);
    // Behind its week's pace too, with 20% left and two of seven days to go:
    // not worth recommending, but where the next chat starts.
    let spare = weekly_account(&mut app, Provider::Claude, 2, 0.80, 0.1);
    let account = app.account_ui.account(&first).unwrap().account.clone();
    app.choose_accounts_for_test(|registry| {
        registry.set_default(&account);
        registry.set_automatic(Provider::Claude);
    });
    app.account_ui.leads = forecast::leads(&app.forecast_inputs(), NOW);
    assert_eq!(named(&app), (vec![spare], Vec::new()));

    // One the reader chose is where new chats start, however little is left.
    app.choose_accounts_for_test(|registry| registry.set_default(&account));
    assert_eq!(named(&app), (vec![first], Vec::new()));
}

/// Every choice of where new chats start takes effect from the open popup,
/// which holds the window's input.
#[test]
fn the_open_popup_chooses_where_new_chats_start() {
    let mut app = app();
    let first = weekly_account(&mut app, Provider::Claude, 1, 0.2, 0.2);
    weekly_account(&mut app, Provider::Claude, 2, 0.4, 0.1);
    drop(app.update(Message::AccountUi(Action::Popover(Some(first.clone())))));
    assert!(app.accounts_popup_is_open());
    for (action, automatic) in [
        (Action::SetAutomatic(Provider::Claude), true),
        (Action::SetDefault(first), false),
        (Action::SetAutomatic(Provider::Claude), true),
    ] {
        let message = Message::AccountUi(action);
        assert!(app.chrome_popup_answers(&message));
        drop(app.update(message));
        assert_eq!(
            app.account_ui.registry.automatic(Provider::Claude),
            automatic
        );
    }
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

    // None of the three belongs in "Running low": every one has a healthy main
    // week, even though 3p is spent, 5-hour is at 6%, and Claude's session is
    // out. Each enabled agent keeps its preview in Reported order, and the
    // second part (`low`) stays empty.
    assert_eq!(
        named(&app),
        (vec![session_out.clone(), low_5h.clone()], Vec::new())
    );
    assert!(app.low_accounts_in_use().is_empty());

    // Under "Only when low", a spent 3p pool, 6% or 0% 5-hour, or out Claude
    // session never brings an account into the bar.
    for provider in [Provider::Claude, Provider::Antigravity] {
        app.settings
            .usage_preview_rows
            .insert(provider.executable().to_owned(), Vec::new());
    }
    assert_eq!(named(&app), (Vec::new(), Vec::new()));
    set_agy(&mut app, &low_5h, 0.46, 1.0, 0.10);
    assert_eq!(named(&app), (Vec::new(), Vec::new()));
    assert!(app.low_accounts_in_use().is_empty());
    app.settings.usage_preview_rows.clear();

    // Where the segment is drawn anyway, the ring stays at 54%, and 5-hour
    // has words of its own ("out until …", or "6% left · 55m").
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
    assert_eq!(
        named(&app),
        (vec![session_out.clone(), low_5h.clone()], Vec::new())
    );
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
    // and its preview marks `low`.
    app.settings.usage_preview_rows.clear();
    let low_week = app
        .account_ui
        .add_managed_fixture(Provider::Antigravity, 14);
    set_agy(&mut app, &low_week, 0.88, 0.20, 0.10);
    chat_on(&mut app, &low_week);
    assert_eq!(
        named(&app),
        (vec![session_out, low_week.clone()], Vec::new())
    );
    assert!(
        app.segment(app.account_ui.account(&low_week).unwrap(), true, NOW)
            .low
    );
    assert_eq!(
        app.low_accounts_in_use()
            .into_iter()
            .map(|account| account.id.clone())
            .collect::<Vec<_>>(),
        vec![low_week]
    );

    // Used-up 5-hour with 54% week left: ring stays at 54%, and 5-hour says
    // "out until …".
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
    let second_claude = account(&mut app, Provider::Claude, 3, 0.92);
    let low = account(&mut app, Provider::Codex, 2, 0.9);
    for id in [&front, &second_claude, &low] {
        let account = app.account_ui.account(id).unwrap().account.clone();
        let name = "a-very-long-login-name-for-one-person@a-long-domain.example.test";
        app.choose_accounts_for_test(|registry| registry.set_label(&account, Some(name.into())));
    }
    chat_on(&mut app, &second_claude);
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
    let accounts_at = |app: &mut Cagents, width: f32| {
        app.window_geometry.width = width;
        accounts_span(&places(app.status_bar().unwrap(), width))
    };
    for (disk, narrow) in [(25, false), (92, true)] {
        app.device_ui.load.set(reading(disk));
        for width in [900.0, 1_199.0, 1_200.0, 1_440.0, 2_560.0] {
            let accounts = accounts_at(&mut app, width).expect("the accounts");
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
            .filter(|l| **l == "New chats start on, Claude Code")
            .count(),
        1,
        "each agent says once where its new chats start: {list_labels:?}"
    );

    // Account details: collapsed by default (no per-meter checkboxes), reveals
    // status-bar checkboxes on ToggleBarChoices, and names the linked folder.
    let agy_acc = app.account_ui.account(&agy_linked).unwrap();
    assert!(app.account_details_origin(agy_acc).is_some_and(|origin| {
        origin.starts_with("Linked folder: ") && origin.contains("agy-account-1")
    }));
    let checkboxes = |element: Element<'_, Message>| -> Vec<(String, bool)> {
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
            .filter_map(|node| {
                Some((
                    node.node().label()?.to_owned(),
                    node.node().toggled() == Some(iced_accessibility::accesskit::Toggled::True),
                ))
            })
            .collect()
    };
    let toggle_description = |element: Element<'_, Message>, name: &str| -> Option<String> {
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
        tree.root().iter().chain(tree.children()).find_map(|node| {
            (node.node().label() == Some(name))
                .then(|| node.node().description().map(str::to_owned))
                .flatten()
        })
    };
    let collapsed_summary = toggle_description(
        app.account_popover_body(app.account_popover_details(agy_acc)),
        "Choose which limits show in the status bar",
    );
    assert_eq!(
        collapsed_summary.as_deref(),
        Some("Weekly"),
        "with no saved choice, Status bar says Weekly"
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
            .any(|(l, checked)| l.contains("Gemini Models · Weekly") && *checked),
        "default weekly row is checked when no entry exists: {expanded_boxes:?}"
    );
    assert!(
        expanded_boxes
            .iter()
            .any(|(l, checked)| l.contains("Gemini Models · 5-hour") && !*checked),
        "5-hour stays unchecked by default: {expanded_boxes:?}"
    );
}

/// Three enabled agents each get one preview in `Account::REPORTED` order
/// regardless of which chat is in front; healthy previews omit names and reset
/// times, low previews say when they reset, the display setting
/// switches between "left" and "used", and the single control's tooltip lists
/// every preview's agent, account, week, reset, and 5-hour figure.
#[test]
fn three_agents_show_weekly_previews_in_reported_order_with_tooltip_details() {
    let mut app = app();
    let claude = weekly_account(&mut app, Provider::Claude, 31, 0.46, 0.20);
    let codex = weekly_account(&mut app, Provider::Codex, 32, 0.28, 0.10);
    let agy = weekly_account(&mut app, Provider::Antigravity, 33, 0.88, 0.94);
    for (id, label) in [
        (&claude, "claude-main"),
        (&codex, "codex-main"),
        (&agy, "agy-main"),
    ] {
        let acc = app.account_ui.account(id).unwrap().account.clone();
        app.choose_accounts_for_test(|registry| registry.set_label(&acc, Some(label.into())));
    }
    chat_on(&mut app, &agy);

    // Reported order is Claude, Codex, Antigravity even with Antigravity in front.
    assert_eq!(
        named(&app),
        (vec![claude.clone(), codex.clone(), agy.clone()], Vec::new())
    );

    let heard = spoken(&app, 1_500.0).unwrap();
    let claude_label = Provider::Claude.label();
    assert!(
        heard.starts_with(&format!(
            "Accounts, {claude_label} 54% left, Codex 72% left, Antigravity 12% left · resets in 2d"
        )),
        "{heard}"
    );
    assert!(heard.contains("5-hour: 6% left · 55m"), "{heard}");
    // No names on any preview (each has one account) and no reset times on healthy ones.
    for label in ["claude-main", "codex-main", "agy-main"] {
        assert!(!heard.contains(label), "unexpected name {label} in {heard}");
    }
    assert!(!heard.contains("resets in 5d"), "healthy reset in {heard}");

    // Each preview's tooltip says everything of its own account: agent,
    // account, its week and its 5-hour limit.
    let tips = spoken_with_tips(&app, 1_500.0);
    assert_eq!(tips.len(), 3, "{tips:?}");
    for ((label, tip), needles) in tips.iter().zip([
        ["claude-main", "Weekly: 54% left", "5-hour: 80% left"],
        ["codex-main", "Weekly: 72% left", "5-hour: 90% left"],
        ["agy-main", "12% left", "6% left"],
    ]) {
        let tip = tip.as_deref().expect("a segment's tooltip");
        for needle in needles {
            assert!(
                tip.contains(needle),
                "missing {needle:?} in {label}'s tooltip:\n{tip}"
            );
        }
    }

    // Respects the reader's "used" display setting.
    app.settings.account_usage_display = AccountUsageDisplay::Used;
    let used_heard = spoken(&app, 1_500.0).unwrap();
    assert!(
        used_heard.contains(&format!(
            "{claude_label} 46% used, Codex 28% used, Antigravity 88% used"
        )),
        "{used_heard}"
    );
}

/// For the agent of the chat in front, the preview speaks for the account that
/// chat runs on (even when it is a second account); for other agents it speaks
/// for the account new chats use. A low default account not spoken for by a
/// preview appears named after the previews.
#[test]
fn chat_in_front_on_second_account_previews_that_account_and_surfaces_low_default() {
    let mut app = app();
    let claude_default = weekly_account(&mut app, Provider::Claude, 41, 0.86, 0.10);
    let claude_second = weekly_account(&mut app, Provider::Claude, 42, 0.40, 0.15);
    let codex_default = weekly_account(&mut app, Provider::Codex, 43, 0.30, 0.10);
    let codex_second = weekly_account(&mut app, Provider::Codex, 44, 0.55, 0.10);
    for (id, label) in [
        (&claude_default, "claude-one"),
        (&claude_second, "claude-two"),
        (&codex_default, "codex-one"),
        (&codex_second, "codex-two"),
    ] {
        let acc = app.account_ui.account(id).unwrap().account.clone();
        app.choose_accounts_for_test(|registry| registry.set_label(&acc, Some(label.into())));
    }
    let claude_def_acc = app
        .account_ui
        .account(&claude_default)
        .unwrap()
        .account
        .clone();
    let codex_def_acc = app
        .account_ui
        .account(&codex_default)
        .unwrap()
        .account
        .clone();
    app.choose_accounts_for_test(|registry| {
        registry.set_default(&claude_def_acc);
        registry.set_default(&codex_def_acc);
    });

    let card = crate::app::chat_ui::tests::live_chat_for_provider(&mut app, Provider::Claude, None);
    live_chat_on(&mut app, card, &claude_second);

    // Claude preview speaks for claude_second (the chat in front); Codex
    // speaks for codex_default (new chats). claude_default is low and in use
    // for new chats, so it is named after the previews.
    assert_eq!(
        named(&app),
        (
            vec![claude_second.clone(), codex_default.clone()],
            vec![claude_default.clone()]
        )
    );

    // Composer names claude_second, so its preview omits its name, while
    // claude_default (in the second part) carries its name.
    let heard = spoken(&app, 1_500.0).unwrap();
    assert!(!heard.contains("claude-two"), "{heard}");
    assert!(!heard.contains("codex-one"), "{heard}");
    assert!(heard.contains("claude-one"), "{heard}");
    assert!(heard.contains("60% left"), "{heard}");
    assert!(heard.contains("70% left"), "{heard}");
    assert!(heard.contains("14% left · resets in 5d"), "{heard}");

    // When the composer hides the account name, the front preview carries it.
    app.settings.composer_status_bar.account = false;
    let heard = spoken(&app, 1_500.0).unwrap();
    assert!(heard.contains("claude-two"), "{heard}");
    assert!(!heard.contains("codex-one"), "{heard}");
}

/// Narrow windows drop bar detail in the exact order: reset times, names,
/// "left"/"used" on agents not in front, figures on agents not in front (icon
/// and ring stay), other agents altogether, then the front preview and
/// anything low last — never cutting a word.
#[test]
fn narrow_windows_shed_bar_detail_in_order_without_cutting_words() {
    use crate::app::device_load_ui::DeviceLoad;
    use crate::device_stats::{Cpu, DeviceStats, Disk, Memory};

    let mut app = app();
    let claude_front = weekly_account(&mut app, Provider::Claude, 51, 0.46, 0.20);
    let claude_low_a = weekly_account(&mut app, Provider::Claude, 52, 0.92, 0.10);
    let claude_low_b = weekly_account(&mut app, Provider::Claude, 53, 0.87, 0.10);
    let codex_other = weekly_account(&mut app, Provider::Codex, 54, 0.28, 0.10);
    let agy_low = weekly_account(&mut app, Provider::Antigravity, 55, 0.88, 0.10);
    for (id, label) in [
        (&claude_front, "work@example.test"),
        (&claude_low_a, "alt-a@example.test"),
        (&claude_low_b, "alt-b@example.test"),
    ] {
        let acc = app.account_ui.account(id).unwrap().account.clone();
        app.choose_accounts_for_test(|registry| registry.set_label(&acc, Some(label.into())));
    }
    chat_on(&mut app, &claude_low_a);
    chat_on(&mut app, &claude_low_b);
    chat_on(&mut app, &claude_front);
    app.settings.composer_status_bar.account = false;

    let BarAccounts { previews, low } = app.bar_accounts();
    assert_eq!(
        previews.iter().map(|a| a.id.clone()).collect::<Vec<_>>(),
        vec![claude_front.clone(), codex_other.clone(), agy_low.clone()]
    );
    assert_eq!(
        low.iter().map(|a| a.id.clone()).collect::<Vec<_>>(),
        vec![claude_low_a.clone(), claude_low_b]
    );
    let seg_front = app.segment(previews[0], true, NOW);
    let seg_codex = app.segment(previews[1], true, NOW);
    let seg_agy = app.segment(previews[2], true, NOW);
    let seg_extra = app.segment(low[0], false, NOW);

    let texts = |seg: &Segment, detail: Detail| -> Option<Vec<Option<String>>> {
        seg.visible_parts(detail).map(|parts| {
            parts
                .into_iter()
                .map(|part| part.text.map(|(words, _)| words))
                .collect()
        })
    };
    let has_rings = |seg: &Segment, detail: Detail| -> bool {
        seg.visible_parts(detail)
            .is_some_and(|parts| parts.iter().any(|part| part.ring.is_some()))
    };

    // Step 0: full — resets on low accounts, names on front & extra low.
    let d0 = DETAILS[0];
    assert!(d0.resets && d0.names && d0.more);
    assert_eq!(seg_front.name.as_deref(), Some("work@example.test"));
    assert_eq!(seg_extra.name.as_deref(), Some("alt-a@example.test"));
    assert_eq!(texts(&seg_front, d0), Some(vec![Some("54% left".into())]));
    assert_eq!(texts(&seg_codex, d0), Some(vec![Some("72% left".into())]));
    assert!(
        texts(&seg_agy, d0).unwrap()[0]
            .as_deref()
            .unwrap()
            .starts_with("12% left · resets in 2d")
    );
    assert!(
        texts(&seg_extra, d0).unwrap()[0]
            .as_deref()
            .unwrap()
            .starts_with("8% left · resets in 5d")
    );

    // Step 1: reset times dropped; names still kept.
    let d1 = DETAILS[1];
    assert!(!d1.resets && d1.names);
    assert_eq!(texts(&seg_agy, d1), Some(vec![Some("12% left".into())]));
    assert_eq!(texts(&seg_extra, d1), Some(vec![Some("8% left".into())]));

    // Step 2: names dropped; full figures kept on all segments.
    let d2 = DETAILS[2];
    assert!(!d2.names);
    assert_eq!(texts(&seg_codex, d2), Some(vec![Some("72% left".into())]));

    // Step 3: "left" dropped on healthy agents not in front (Codex), kept on
    // front and anything low.
    let d3 = DETAILS[3];
    assert_eq!(texts(&seg_codex, d3), Some(vec![Some("72%".into())]));
    assert_eq!(texts(&seg_front, d3), Some(vec![Some("54% left".into())]));
    assert_eq!(texts(&seg_agy, d3), Some(vec![Some("12% left".into())]));
    assert_eq!(texts(&seg_extra, d3), Some(vec![Some("8% left".into())]));

    // Step 4: figures dropped on healthy agents not in front; icon & ring stay.
    let d4 = DETAILS[4];
    assert_eq!(texts(&seg_codex, d4), Some(vec![None]));
    assert!(has_rings(&seg_codex, d4));
    assert_eq!(texts(&seg_front, d4), Some(vec![Some("54% left".into())]));
    assert_eq!(texts(&seg_agy, d4), Some(vec![Some("12% left".into())]));

    // Step 5: healthy non-front agents dropped altogether; front and low stay.
    let d5 = DETAILS[5];
    assert_eq!(texts(&seg_codex, d5), None);
    assert_eq!(texts(&seg_front, d5), Some(vec![Some("54% left".into())]));
    assert_eq!(texts(&seg_agy, d5), Some(vec![Some("12% left".into())]));
    assert_eq!(texts(&seg_extra, d5), Some(vec![Some("8% left".into())]));

    // Step 6: "left" dropped on front and low too.
    let d6 = DETAILS[6];
    assert_eq!(texts(&seg_front, d6), Some(vec![Some("54%".into())]));
    assert_eq!(texts(&seg_agy, d6), Some(vec![Some("12%".into())]));
    assert_eq!(texts(&seg_extra, d6), Some(vec![Some("8%".into())]));

    // Step 7: front and low down to icon and ring only.
    let d7 = DETAILS[7];
    assert_eq!(texts(&seg_front, d7), Some(vec![None]));
    assert_eq!(texts(&seg_agy, d7), Some(vec![None]));
    assert_eq!(texts(&seg_extra, d7), Some(vec![None]));
    assert!(has_rings(&seg_front, d7) && has_rings(&seg_agy, d7) && has_rings(&seg_extra, d7));
    assert!(d7.more);

    // Step 8: "+N more" also drops as final fallback.
    let d8 = DETAILS[8];
    assert!(!d8.more);
    assert!(has_rings(&seg_front, d8) && has_rings(&seg_agy, d8));

    // Also verify "used" is stripped identically at Step 3.
    app.settings.account_usage_display = AccountUsageDisplay::Used;
    let codex_used = app.segment(app.account_ui.account(&codex_other).unwrap(), true, NOW);
    assert_eq!(texts(&codex_used, d2), Some(vec![Some("28% used".into())]));
    assert_eq!(texts(&codex_used, d3), Some(vec![Some("28%".into())]));
    app.settings.account_usage_display = AccountUsageDisplay::Left;

    // Across wide and narrow viewports, the bar stays inside its room and
    // keeps the computer's figures and device control intact at the right.
    app.device_ui.load.set(DeviceLoad::Live(DeviceStats {
        cpu: Some(Cpu {
            percent: 12,
            cores: 16,
            load_centi: 180,
        }),
        memory: Some(Memory {
            used: 40,
            total: 100,
            swap_used: 0,
            swap_total: 0,
        }),
        disk: Some(Disk {
            used: 35,
            total: 100,
        }),
    }));
    let mut widths = Vec::new();
    for width in [1_500.0_f32, 1_200.0, 1_000.0, 700.0, 500.0] {
        app.window_geometry.width = width;
        let nodes = places(app.status_bar().unwrap(), width);
        let accounts = accounts_span(&nodes).expect("the accounts");
        let device = nodes
            .iter()
            .find(|(label, ..)| label.contains("Device: "))
            .map(|(_, from, to)| (*from, *to))
            .expect("device control");
        let load = nodes
            .iter()
            .find(|(label, ..)| label.contains("CPU: 12%"))
            .map(|(_, from, to)| (*from, *to));
        assert!(accounts.0 >= 0.0, "{width}: {accounts:?}");
        assert!(device.1 <= f64::from(width), "{width}: {device:?}");
        assert_eq!(load.is_some(), width >= 1_200.0, "{width}");
        if let Some(load) = load {
            assert!(accounts.1 <= load.0, "{width}: {accounts:?} {load:?}");
            assert!(load.1 <= device.0, "{width}: {load:?} {device:?}");
        } else {
            assert!(accounts.1 <= device.0, "{width}: {accounts:?} {device:?}");
        }
        widths.push(accounts.1 - accounts.0);
    }
    // Narrower windows actually shed content so the button shrinks.
    assert!(
        widths.last().unwrap() < widths.first().unwrap(),
        "bar should shrink across narrow steps: {widths:?}"
    );
}

/// When the reader chose rows for an agent and the account currently in the
/// bar reports none of them (another plan or another login), the bar falls
/// back to that account's main week as if there were no saved entry, while
/// keeping the saved choice untouched.
#[test]
fn chosen_rows_unreported_by_previewed_account_fall_back_to_week_and_keep_choice() {
    let mut app = app();
    let with_fable = weekly_account(&mut app, Provider::Claude, 61, 0.40, 0.20);
    let without_fable = weekly_account(&mut app, Provider::Claude, 62, 0.46, 0.95);
    app.account_ui
        .account_mut(&with_fable)
        .unwrap()
        .usage_for_test()
        .snapshot
        .as_mut()
        .unwrap()
        .windows
        .push(UsageWindow {
            key: "weekly_scoped:Fable".into(),
            kind: account::WindowKind::Scoped,
            label: "Fable".into(),
            used: 0.30,
            resets_at: Some(unix_seconds(NOW) + 5 * 86_400),
            span_secs: Some(7 * 86_400),
            binding: false,
        });
    let saved = vec!["window:weekly_scoped:Fable".to_owned()];
    app.settings
        .usage_preview_rows
        .insert(Provider::Claude.executable().to_owned(), saved.clone());

    let fable_card = chat_on(&mut app, &with_fable);
    assert_eq!(named(&app), (vec![with_fable.clone()], Vec::new()));
    let fable_seg = app.segment(app.account_ui.account(&with_fable).unwrap(), true, NOW);
    assert_eq!(fable_seg.figures.len(), 1);
    assert_eq!(fable_seg.figures[0].text, "Fable: 70% left");

    // Switching to an account that does not report Fable keeps the agent in
    // the bar showing its main week (plus warning 5-hour), without altering
    // the saved choice.
    chat_on(&mut app, &without_fable);
    assert_eq!(named(&app), (vec![without_fable.clone()], Vec::new()));
    let fallback = app.segment(app.account_ui.account(&without_fable).unwrap(), true, NOW);
    assert_eq!(fallback.figures.len(), 2);
    assert_eq!(fallback.figures[0].text, "54% left");
    assert_eq!(fallback.figures[0].tone, ChipTone::Current);
    assert_eq!(fallback.figures[0].usage_fraction, Some(0.54));
    assert!(
        fallback.figures[1].text.starts_with("5-hour: 5% left"),
        "{}",
        fallback.figures[1].text
    );
    let heard = spoken(&app, 1_500.0).unwrap();
    assert!(heard.contains("54% left"), "{heard}");
    assert!(!heard.contains("Weekly:"), "{heard}");
    assert_eq!(
        app.settings.usage_preview_rows.get("claude"),
        Some(&saved),
        "saved row choice stays untouched"
    );

    // When that account's main week is also low, it shows the low week once
    // (no duplicate Weekly figure) with its reset time.
    let snapshot = app
        .account_ui
        .account_mut(&without_fable)
        .unwrap()
        .usage_for_test()
        .snapshot
        .as_mut()
        .unwrap();
    snapshot.windows[1].used = 0.88;
    snapshot.refresh_status(false, false);
    let low_fallback = app.segment(app.account_ui.account(&without_fable).unwrap(), true, NOW);
    assert_eq!(low_fallback.figures.len(), 2);
    assert_eq!(low_fallback.figures[0].text, "12% left");
    assert_eq!(low_fallback.figures[0].tone, ChipTone::Low);
    assert!(
        low_fallback.figures[0]
            .when
            .as_deref()
            .is_some_and(|when| when.starts_with("resets in 5d")),
        "{:?}",
        low_fallback.figures[0].when
    );

    // Unreported Extra usage ("credits") falls back the same way and keeps the
    // saved selection.
    let credits_only = vec!["credits".to_owned()];
    app.settings.usage_preview_rows.insert(
        Provider::Claude.executable().to_owned(),
        credits_only.clone(),
    );
    assert_eq!(named(&app), (vec![without_fable.clone()], Vec::new()));
    let credits_fallback = app.segment(app.account_ui.account(&without_fable).unwrap(), true, NOW);
    assert_eq!(credits_fallback.figures[0].text, "12% left");
    assert_eq!(
        app.settings.usage_preview_rows.get("claude"),
        Some(&credits_only)
    );

    // Returning to the account that reports the chosen row uses it again.
    app.settings
        .usage_preview_rows
        .insert(Provider::Claude.executable().to_owned(), saved);
    let _ = app.workspace.focus(fable_card);
    app.note_agent_in_front();
    let restored = app.segment(app.account_ui.account(&with_fable).unwrap(), true, NOW);
    assert_eq!(restored.figures.len(), 1);
    assert_eq!(restored.figures[0].text, "Fable: 70% left");
}

/// The scope of the open accounts popup.
fn open_scope(app: &Cagents) -> Option<PopupScope> {
    app.accounts_popup_scope()
}

/// The account rows of the open popup's list, by the name each starts with.
fn listed(app: &Cagents) -> Vec<String> {
    let names: Vec<String> = app
        .popup_accounts()
        .map(|account| app.account_ui.display_name(account))
        .collect();
    controls(app.account_popover_content(), 360.0)
        .into_iter()
        .filter(|label| {
            names
                .iter()
                .any(|name| label.starts_with(&format!("{name}, ")))
        })
        .collect()
}

/// The icon opens the popup on every account; each preview opens one of its
/// own, on its agent's accounts only, beside it; and an agent with one
/// account goes straight to that account's details.
#[test]
fn each_bar_control_opens_its_own_popup() {
    let mut app = app();
    app.settings.show_status_bar = true;
    let claude_a = weekly_account(&mut app, Provider::Claude, 1, 0.40, 0.10);
    let claude_b = weekly_account(&mut app, Provider::Claude, 2, 0.30, 0.10);
    let codex = weekly_account(&mut app, Provider::Codex, 3, 0.20, 0.10);
    assert_eq!(
        named(&app).0,
        vec![claude_a.clone(), codex.clone()],
        "a preview for each agent"
    );
    let controls_now = controls(app.status_bar_accounts(), 1_400.0);
    assert_eq!(controls_now.first().map(String::as_str), Some("Accounts"));

    drop(app.update(Message::AccountUi(Action::AccountList(PopupScope::All))));
    assert_eq!(open_scope(&app), Some(PopupScope::All));
    assert_eq!(listed(&app).len(), 3, "every account");

    let claude = PopupScope::Provider(Provider::Claude);
    drop(app.update(Message::AccountUi(Action::AccountList(claude))));
    assert_eq!(
        open_scope(&app),
        Some(claude),
        "one popup, in the other's place"
    );
    assert!(app.account_popover().is_none(), "two accounts: their list");
    let rows = listed(&app);
    assert_eq!(rows.len(), 2, "{rows:?}");
    let codex_name = app
        .account_ui
        .display_name(app.account_ui.account(&codex).unwrap());
    assert!(
        rows.iter().all(|row| !row.starts_with(&codex_name)),
        "{rows:?}"
    );

    // One of its rows opens that account's details beside the same control,
    // whose way back is to its agent's accounts.
    drop(app.update(Message::AccountUi(Action::Popover(Some(claude_b.clone())))));
    assert_eq!(open_scope(&app), Some(claude));
    assert_eq!(
        app.account_popover().map(|account| &account.id),
        Some(&claude_b)
    );
    let back = format!("All {} accounts", Provider::Claude.label());
    assert!(
        controls(app.account_popover_content(), 360.0).contains(&back),
        "{back}"
    );
    drop(app.update(Message::AccountUi(Action::AccountList(claude))));
    assert_eq!(open_scope(&app), Some(claude));
    assert!(app.account_popover().is_none());

    let codex_scope = PopupScope::Provider(Provider::Codex);
    drop(app.update(Message::AccountUi(Action::AccountList(codex_scope))));
    assert_eq!(open_scope(&app), Some(codex_scope));
    assert_eq!(
        app.account_popover().map(|account| &account.id),
        Some(&codex),
        "a list of one is that one's details"
    );
    assert!(
        !controls(app.account_popover_content(), 360.0)
            .iter()
            .any(|label| label.starts_with("All ")),
        "no way back to a list of one"
    );
}

/// Pressed again, a preview closes its popup and keeps the keyboard; Escape
/// in it returns the keyboard to that preview.
#[test]
fn a_preview_toggles_its_popup_and_escape_returns_to_it() {
    use crate::app::tests::Keyboard;
    use cosmic::iced::keyboard::key::Named;
    let mut app = app();
    app.settings.show_status_bar = true;
    weekly_account(&mut app, Provider::Claude, 1, 0.40, 0.10);
    weekly_account(&mut app, Provider::Codex, 2, 0.20, 0.10);
    let scope = PopupScope::Provider(Provider::Codex);
    let control = scope.opener();
    let mut keyboard = Keyboard::new(&mut app);
    keyboard.focus(&control);
    keyboard.press(Named::Enter);
    assert_eq!(keyboard.app.accounts_popup_scope(), Some(scope));
    keyboard.press(Named::Escape);
    assert_eq!(keyboard.app.accounts_popup_scope(), None);
    assert_eq!(keyboard.focused(), Some(control.clone()));
    keyboard.press(Named::Enter);
    assert_eq!(keyboard.app.accounts_popup_scope(), Some(scope));
    keyboard.focus(&control);
    keyboard.press(Named::Enter);
    assert_eq!(
        keyboard.app.accounts_popup_scope(),
        None,
        "its control closes it"
    );
    assert_eq!(keyboard.focused(), Some(control));
}

/// An agent's popup keeps the preview it hangs from while it is open, even
/// once that preview is turned off in it, which then goes when it closes.
#[test]
fn an_open_popup_keeps_its_preview_until_it_closes() {
    let mut app = app();
    app.settings.show_status_bar = true;
    weekly_account(&mut app, Provider::Claude, 1, 0.40, 0.10);
    weekly_account(&mut app, Provider::Codex, 2, 0.20, 0.10);
    let codex = PopupScope::Provider(Provider::Codex);
    let has_codex = |app: &Cagents| {
        controls(app.status_bar_accounts(), 1_400.0)
            .iter()
            .any(|label| label.starts_with(Provider::Codex.label()))
    };
    drop(app.update(Message::AccountUi(Action::AccountList(codex))));
    app.settings
        .usage_preview_rows
        .insert(Provider::Codex.executable().to_owned(), Vec::new());
    app.reconcile_account_popover();
    assert_eq!(open_scope(&app), Some(codex));
    assert!(has_codex(&app), "the open popup's preview stays");
    drop(app.update(Message::AccountUi(Action::Dismiss(codex.opener()))));
    assert_eq!(open_scope(&app), None);
    assert!(!has_codex(&app), "turned off, it goes once closed");
}

/// A preview that was in the bar only for its open popup goes as that closes,
/// so the keyboard goes back to the icon beside it.
#[test]
fn escape_returns_to_the_icon_where_the_preview_went_with_its_popup() {
    use crate::app::tests::Keyboard;
    use cosmic::iced::keyboard::key::Named;
    let mut app = app();
    app.settings.show_status_bar = true;
    weekly_account(&mut app, Provider::Claude, 1, 0.40, 0.10);
    weekly_account(&mut app, Provider::Codex, 2, 0.20, 0.10);
    let scope = PopupScope::Provider(Provider::Codex);
    let mut keyboard = Keyboard::new(&mut app);
    keyboard.focus(&scope.opener());
    keyboard.press(Named::Enter);
    assert_eq!(keyboard.app.accounts_popup_scope(), Some(scope));
    keyboard
        .app
        .settings
        .usage_preview_rows
        .insert(Provider::Codex.executable().to_owned(), Vec::new());
    keyboard.press(Named::Escape);
    assert_eq!(keyboard.app.accounts_popup_scope(), None);
    assert_eq!(keyboard.focused(), Some(PopupScope::All.opener()));
}

/// An app whose figures are of now, which opening a popup goes by.
fn app_now() -> Cagents {
    let mut app = app();
    app.settings.show_status_bar = true;
    app.account_ui.now_ms = now_ms();
    app
}

/// Where there is no room for the preview of an agent that isn't in front,
/// it is in the bar while its popup hangs from it, and only then.
#[test]
fn a_narrow_bar_keeps_the_preview_whose_popup_is_open() {
    let mut app = app_now();
    let front = account(&mut app, Provider::Claude, 1, 0.41);
    account(&mut app, Provider::Codex, 2, 0.2);
    chat_on(&mut app, &front);
    let least = DETAILS[DETAILS.len() - 1];
    let left = |app: &Cagents| -> Vec<Provider> {
        app.bar_segments()
            .iter()
            .filter(|segment| segment.visible_parts(least).is_some())
            .map(|segment| segment.provider)
            .collect()
    };
    assert_eq!(left(&app), [Provider::Claude]);
    let codex = PopupScope::Provider(Provider::Codex);
    drop(app.update(Message::AccountUi(Action::AccountList(codex))));
    assert_eq!(open_scope(&app), Some(codex));
    assert_eq!(left(&app), [Provider::Claude, Provider::Codex]);
    drop(app.update(Message::AccountUi(Action::Dismiss(codex.opener()))));
    assert_eq!(left(&app), [Provider::Claude]);
}

/// The account the bar names as running low opens on those running low when
/// it is pressed.
#[test]
fn pressing_the_account_running_low_opens_those_running_low() {
    let mut app = app_now();
    let front = account(&mut app, Provider::Claude, 1, 0.41);
    let low = account(&mut app, Provider::Claude, 2, 0.92);
    chat_on(&mut app, &low);
    chat_on(&mut app, &front);
    assert_eq!(named(&app), (vec![front], vec![low.clone()]));
    let scope = app.bar_segments()[1].scope;
    assert_eq!(scope, PopupScope::RunningLow);
    drop(app.update(Message::AccountUi(Action::AccountList(scope))));
    assert_eq!(open_scope(&app), Some(scope));
    assert_eq!(app.account_popover().map(|account| &account.id), Some(&low));
}

/// In a narrow window an answer takes the figures' place, but not while an
/// agent's popup hangs from one of them. The popup on every account hangs
/// from the icon, which stays.
#[test]
fn an_answer_leaves_the_preview_an_open_popup_hangs_from() {
    let mut app = app();
    app.settings.show_status_bar = true;
    weekly_account(&mut app, Provider::Claude, 1, 0.40, 0.10);
    app.window_geometry.width = 900.0;
    assert!(!app.answer_takes_figures(), "nothing is said");
    app.notices.record(TransientNotice::error(
        Raised::Asked,
        "Couldn't close the terminal.",
    ));
    app.settle_notice_row();
    assert!(app.answer_takes_figures());
    for (scope, takes) in [
        (PopupScope::All, true),
        (PopupScope::Provider(Provider::Claude), false),
    ] {
        drop(app.update(Message::AccountUi(Action::AccountList(scope))));
        assert_eq!(open_scope(&app), Some(scope));
        assert_eq!(app.answer_takes_figures(), takes, "{scope:?}");
    }
}

/// An account opened from elsewhere, such as a chat's shortcut, opens beside
/// its agent's preview; one no control in the bar speaks for opens beside the
/// icon; and the account running low after the previews opens on those
/// running low.
#[test]
fn an_account_opens_beside_the_control_that_speaks_for_it() {
    let mut app = app();
    app.settings.show_status_bar = true;
    let front = account(&mut app, Provider::Claude, 1, 0.41);
    let low = account(&mut app, Provider::Claude, 2, 0.92);
    let codex = account(&mut app, Provider::Codex, 3, 0.2);
    chat_on(&mut app, &low);
    chat_on(&mut app, &front);
    assert_eq!(
        named(&app),
        (vec![front.clone(), codex.clone()], vec![low.clone()])
    );

    drop(app.update(Message::AccountUi(Action::Popover(Some(codex.clone())))));
    assert_eq!(
        open_scope(&app),
        Some(PopupScope::Provider(Provider::Codex))
    );
    drop(app.update(Message::ChromeUi(crate::app::chrome_ui::Action::Close)));

    // Its agent has a preview, which the popup on its accounts hangs from.
    drop(app.update(Message::AccountUi(Action::Popover(Some(low.clone())))));
    assert_eq!(
        open_scope(&app),
        Some(PopupScope::Provider(Provider::Claude))
    );
    drop(app.update(Message::ChromeUi(crate::app::chrome_ui::Action::Close)));

    // Opened as the bar's control does, at the time its figures are of.
    app.account_ui.now_ms = NOW;
    drop(
        app.open_chrome_popup(crate::app::chrome_ui::Popup::Accounts(
            PopupScope::RunningLow,
        )),
    );
    assert_eq!(open_scope(&app), Some(PopupScope::RunningLow));
    assert_eq!(
        app.account_popover().map(|account| &account.id),
        Some(&low),
        "the one running low"
    );
    drop(app.update(Message::ChromeUi(crate::app::chrome_ui::Action::Close)));

    // Under "Only when low" Codex has no preview: the icon speaks for it.
    app.settings
        .usage_preview_rows
        .insert(Provider::Codex.executable().to_owned(), Vec::new());
    drop(app.update(Message::AccountUi(Action::Popover(Some(codex.clone())))));
    assert_eq!(open_scope(&app), Some(PopupScope::All));
    assert_eq!(
        app.account_popover().map(|account| &account.id),
        Some(&codex)
    );
}

/// The bar takes color only where the chat in front waits for the reader: its
/// account takes no work and no other one takes over from it.
#[test]
fn the_bar_takes_color_only_when_the_chat_in_front_cannot_go_on() {
    let theme = &cosmic::Theme::dark();
    let muted = crate::design::muted_text(theme).color;
    let warning = crate::design::warning_text(theme).color;
    let inks = |app: &Cagents| -> Vec<Option<iced::Color>> {
        app.bar_segments()
            .iter()
            .flat_map(|segment| {
                segment
                    .figures
                    .iter()
                    .map(move |figure| segment.ink(figure.tone)(theme).color)
            })
            .collect()
    };
    // The routing the bar asks reads the clock.
    let now = now_ms();
    let mut app = app();
    app.account_ui.now_ms = now;
    let set = |app: &mut Cagents, id: &AccountId, used: f32| {
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
        snapshot.detail = None;
        snapshot.windows = vec![UsageWindow {
            key: "weekly".into(),
            kind: account::WindowKind::Weekly,
            label: "Weekly".into(),
            used,
            resets_at: Some(unix_seconds(now) + 86_400),
            span_secs: Some(7 * 86_400),
            binding: false,
        }];
        snapshot.refresh_status(false, false);
        app.account_ui
            .account_mut(id)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(snapshot);
    };
    let front = weekly_account(&mut app, Provider::Claude, 1, 0.5, 0.1);
    let codex = weekly_account(&mut app, Provider::Codex, 2, 0.5, 0.1);
    set(&mut app, &front, 0.95);
    set(&mut app, &codex, 1.0);
    // Started on the reader's default, the chat may leave it.
    let default = app.account_ui.account(&front).unwrap().account.clone();
    app.account_ui.set_default_fixture(&default);
    chat_on(&mut app, &front);
    assert_eq!(
        inks(&app),
        [muted, muted],
        "low, and another agent's that is out"
    );

    set(&mut app, &front, 1.0);
    assert_eq!(inks(&app), [warning, muted], "out, with nowhere to go");

    let other = weekly_account(&mut app, Provider::Claude, 3, 0.5, 0.1);
    set(&mut app, &other, 0.2);
    assert!(
        inks(&app).iter().all(|ink| *ink == muted),
        "another account takes over"
    );
}

/// What ends at the popover's edges is as far from one side as from the
/// other, its scrollbar's room included, and the heading's icon and the
/// choice of new chats' account end where the rows do.
#[test]
fn the_popover_is_even_on_both_sides() {
    let mut app = app();
    let id = account(&mut app, Provider::Claude, 1, 0.85);
    let name = app
        .account_ui
        .display_name(app.account_ui.account(&id).unwrap());
    account(&mut app, Provider::Claude, 2, 0.25);
    drop(app.update(Message::AccountUi(Action::AccountList(
        PopupScope::Provider(Provider::Claude),
    ))));
    let placed = crate::ui_controls::accessibility_probe::control_bounds(
        app.account_popover_content(),
        700.0,
    );
    let find = |start: &str| {
        placed
            .iter()
            .find(|(label, _)| label.starts_with(start))
            .map(|(_, at)| (at.x, at.x + at.width))
            .unwrap_or_else(|| panic!("{start}: {placed:?}"))
    };
    let choice = find("New chats start on");
    let (manage_from, manage_to) = find("Manage accounts");
    let row = find(&name);
    let width = super::super::account_popover_width();
    assert!((row.0 - (width - row.1)).abs() < 0.5, "{placed:?}");
    assert!((choice.1 - row.1).abs() < 0.5, "{placed:?}");
    let glyph_end = f32::midpoint(manage_from, manage_to) + f32::from(design::ROW_ICON_SIZE) / 2.0;
    assert!(
        (glyph_end - (row.1 - design::list::INSET)).abs() < 0.5,
        "{placed:?}"
    );
}

/// Escape in the open menu of where new chats start closes that menu, and
/// only the next one the popover behind it.
#[test]
fn escape_closes_the_new_chats_menu_before_the_popover() {
    use crate::app::dialog_ui::tests::key_press;
    use iced::advanced::{clipboard, mouse, widget::operation};
    use iced::keyboard::key::Named;
    use iced::runtime::{UserInterface, user_interface::Cache};

    let mut app = app();
    account(&mut app, Provider::Claude, 1, 0.85);
    account(&mut app, Provider::Claude, 2, 0.25);
    drop(app.update(Message::AccountUi(Action::AccountList(
        PopupScope::Provider(Provider::Claude),
    ))));
    let mut renderer = crate::app::tests::headless_renderer();
    let messages = {
        let mut ui = UserInterface::build(
            app.account_popover_content(),
            iced::Size::new(700.0, 900.0),
            Cache::new(),
            &mut renderer,
        );
        ui.operate(
            &renderer,
            &mut operation::focusable::focus(new_chats_id(Provider::Claude)),
        );
        let mut messages = Vec::new();
        for key in [Named::Enter, Named::Escape] {
            let (_, statuses) = ui.update(
                &[iced::Event::Keyboard(key_press(key))],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(statuses, [iced::event::Status::Captured], "{key:?}");
        }
        messages
    };
    for message in messages {
        drop(app.update(message));
    }
    for (captured, stays) in [(true, true), (false, false)] {
        drop(app.update(Message::KeyEvent {
            event: key_press(Named::Escape),
            captured,
        }));
        assert_eq!(app.accounts_popup_is_open(), stays);
    }
}
