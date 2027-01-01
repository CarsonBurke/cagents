use super::*;
use crate::{
    model::{BrowserRestoreFidelity, BrowserSession, ChannelId, TerminalId},
    workspace_model::views::{Pane, View},
};

fn lineage() -> Lineage {
    Lineage(TerminalId::new())
}

fn browser_card(browser: BrowserId) -> CardState {
    let url = Url::parse("https://example.test/").unwrap();
    CardState {
        id: CardId::new(),
        generation: 0,
        title: "Browser".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::Browser(BrowserSession {
            id: browser,
            current_url: url.clone(),
            history: vec![url],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        }),
    }
}

/// A model whose channel view, read at `read`, shows `card`.
fn shown(card: &CardState, read: u64) -> (WorkspaceModel, HashMap<Scope, u64>) {
    let scope = Scope::Channel(ChannelId::new());
    let mut model = WorkspaceModel::default();
    model.views.push(View {
        scope: scope.clone(),
        revision: 1,
        panes: vec![Pane::from_card(card, None).unwrap()],
        retired: Vec::new(),
        chat_pane_successions: Vec::new(),
    });
    (model, HashMap::from([(scope, read)]))
}

fn agent(browser: BrowserId, lineage: Lineage, control: BrowserControl) -> BrowserAgent {
    BrowserAgent {
        browser,
        lineage,
        name: "Ada".into(),
        control,
    }
}

fn recorded<'a>(
    persons: &'a HashSet<BrowserId>,
    agents: &'a HashMap<BrowserId, Lineage>,
) -> Recorded<'a> {
    Recorded {
        persons,
        agents,
        partial: false,
    }
}

#[test]
fn a_pane_is_an_agents_only_once_the_window_knows_its_owners_as_new_as_its_view() {
    let browser = BrowserId::new();
    let card = browser_card(browser);
    let (mut model, sequences) = shown(&card, 7);

    let none = HashSet::new();
    let no_agents = HashMap::new();
    let nothing = recorded(&none, &no_agents);
    // Before any model, as when the daemon is away or has no model to
    // give, a restored pane may be an agent's the window hasn't heard of.
    assert_eq!(
        owner(&model, None, &sequences, nothing, card.id, browser),
        (Owner::Unknown, false)
    );
    // One the window has known to be the person's stays the person's.
    let persons = HashSet::from([browser]);
    for through in [None, Some(5)] {
        assert_eq!(
            owner(
                &model,
                through,
                &sequences,
                recorded(&persons, &no_agents),
                card.id,
                browser
            ),
            (Owner::Person, true)
        );
    }
    // One it has known to be an agent's stays the agent's, with no model
    // at all, and even were it recorded as the person's too.
    let lineage = lineage();
    let agents = HashMap::from([(browser, lineage)]);
    for through in [None, Some(5), Some(7)] {
        for persons in [&none, &persons] {
            assert_eq!(
                owner(
                    &model,
                    through,
                    &sequences,
                    recorded(persons, &agents),
                    card.id,
                    browser
                ),
                (Owner::Agent(lineage), true)
            );
        }
    }
    // A receipt or a scoped read showed the view as of sequence 7, ahead of
    // the edges that list agent panes: the edge that inserted the pane may
    // not have arrived.
    assert_eq!(
        owner(&model, Some(5), &sequences, nothing, card.id, browser),
        (Owner::Unknown, false)
    );
    // The edges caught up and listed no agent for it, which the window may
    // rely on from now on.
    assert_eq!(
        owner(&model, Some(7), &sequences, nothing, card.id, browser),
        (Owner::Person, true)
    );
    // A pane only this window holds is one the person opened here, or one a
    // whole record would name were it an agent's; that no view holds it
    // now isn't for a later start to rely on.
    let local = browser_card(BrowserId::new());
    let CardKind::Browser(session) = &local.kind else {
        unreachable!()
    };
    assert_eq!(
        owner(&model, Some(0), &sequences, nothing, local.id, session.id),
        (Owner::Person, false)
    );
    // With no whole record, as on the first start after an upgrade or with
    // the record lost, it may be an agent's page the daemon has forgotten.
    let partial = Recorded {
        partial: true,
        ..nothing
    };
    assert_eq!(
        owner(&model, Some(0), &sequences, partial, local.id, session.id),
        (Owner::Unknown, false)
    );
    // Listed, it is the agent's whatever the sequences say.
    model
        .browser_agents
        .push(agent(browser, lineage, BrowserControl::Agent));
    for through in [None, Some(5), Some(7)] {
        assert_eq!(
            owner(&model, through, &sequences, nothing, card.id, browser),
            (Owner::Agent(lineage), true)
        );
    }
}

#[test]
fn the_window_knows_owners_through_the_newest_model_or_edge() {
    let mut state = State::default();
    assert_eq!(state.through, None);
    state.known_through(9);
    state.known_through(4);
    assert_eq!(state.through, Some(9));
    state.forget_registry();
    assert_eq!(state.through, None);
}

#[test]
fn the_indicator_names_the_agent_and_offers_the_other_hand_over() {
    let agent = indicator("Ada", BrowserControl::Agent, AgentPages::Run, false);
    assert_eq!(agent.chip, "Ada");
    assert!(
        agent
            .tip
            .starts_with("Ada opened this page and controls it.")
    );
    assert_eq!(
        agent.action,
        Some(HandOver {
            label: "Take over",
            name: "Take over this page from Ada".into(),
            control: BrowserControl::Person,
        })
    );
    let person = indicator("Ada", BrowserControl::Person, AgentPages::Run, false);
    assert!(person.tip.contains("you took it over"));
    assert_eq!(
        person.action,
        Some(HandOver {
            label: "Return",
            name: "Return this page to Ada".into(),
            control: BrowserControl::Agent,
        })
    );
    let ended = indicator("Ada", BrowserControl::Ended, AgentPages::Run, false);
    assert_eq!(ended.action, None);
    assert!(ended.tip.contains("has ended"));
    assert!(!agent.live, "an agent not connected shows no live dot");
    let connected = indicator("Ada", BrowserControl::Agent, AgentPages::Run, true);
    assert!(connected.live);
    assert!(
        connected
            .tip
            .starts_with("Ada opened this page and controls it. An agent is connected to it now.")
    );
    let take_over = connected.action.expect("Take over stays the action");
    assert_eq!(take_over.label, "Take over");
    assert_eq!(
        take_over.name,
        "Take over this page from Ada; an agent is connected to it now"
    );
    for control in [BrowserControl::Person, BrowserControl::Ended] {
        assert!(
            !indicator("Ada", control, AgentPages::Run, true).live,
            "only a page the agent controls shows it connected"
        );
    }
    // The chip keeps the whole name, which it fades past its budget rather
    // than ending in an ellipsis; the tooltip says it whole.
    let long = "a".repeat(INDICATOR_NAME + 5);
    let shortened = indicator(&long, BrowserControl::Agent, AgentPages::Run, false);
    assert_eq!(shortened.chip, long);
    assert!(shortened.tip.starts_with(&long));
}

#[test]
fn where_agents_pages_cannot_run_the_indicator_only_names_the_agent() {
    let why = "Agents' pages need the integrated browser.";
    for control in [BrowserControl::Agent, BrowserControl::Person] {
        let shown = indicator("Ada", control, AgentPages::NoBrowser, false);
        assert_eq!(shown.chip, "Ada");
        assert_eq!(shown.action, None);
        assert_eq!(shown.tip, format!("Ada opened this page. {why}"));
    }
    assert!(
        indicator("Ada", BrowserControl::Ended, AgentPages::NoBrowser, false)
            .tip
            .contains("has ended")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_agents_page_opens_only_in_its_own_profile() {
    let lineage = lineage();
    let profile = profile(lineage).unwrap();
    assert_eq!(profile.as_str(), lineage.0.as_uuid().simple().to_string());
    assert_eq!(launch(Owner::Agent(lineage)), Launch::Open(Some(profile)));
    assert_eq!(launch(Owner::Person), Launch::Open(None));
    assert_eq!(launch(Owner::Unknown), Launch::Wait);
}

fn app_with_agent_page(control: BrowserControl) -> (Cagents, CardId, BrowserId) {
    let browser = BrowserId::new();
    let card = browser_card(browser);
    let id = card.id;
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.durable = Arc::new(WorkspaceState {
        cards: vec![card].into(),
        focused: Some(id),
        ..WorkspaceState::default()
    });
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace_model
        .browser_agents
        .push(agent(browser, lineage(), control));
    (app, id, browser)
}

#[test]
fn an_agents_page_is_titled_for_its_agent() {
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    drop(app.settle_browser_agents());
    assert_eq!(app.browser_agent_title(browser), Some("Ada · Browser"));
    let state = app.card_state(card).unwrap().clone();
    assert_eq!(app.card_display_title(&state), "Ada · Browser");
    assert!(app.browser_agent_indicator(card, browser).is_some());

    // Closed or forgotten, it is an ordinary page again.
    app.workspace_model.browser_agents.clear();
    drop(app.settle_browser_agents());
    assert_eq!(app.card_display_title(&state), "example.test");
    assert!(app.browser_agent_indicator(card, browser).is_none());
}

#[test]
fn browser_agent_indicator_resolves_owner_provider_and_open_session() {
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    let owner_lineage = app.workspace_model.browser_agents[0].lineage.0;
    let dir = tempfile::tempdir().unwrap();
    let owner_session = crate::chat::fresh_session(
        Provider::Codex,
        owner_lineage,
        dir.path().to_path_buf(),
        &crate::account::Account::system(Provider::Codex),
    )
    .unwrap();
    let owner_card = CardState {
        id: CardId::new(),
        kind: CardKind::Chat(owner_session),
        ..super::super::tests::terminal_card_state()
    };
    let owner_card_id = owner_card.id;
    Arc::make_mut(&mut app.durable).cards.push(owner_card);

    let agent = app.browser_agent(browser).unwrap();
    assert_eq!(
        app.browser_agent_owner(agent),
        (Some(Provider::Codex), Some((owner_card_id, false)))
    );
    assert!(app.browser_agent_indicator(card, browser).is_some());

    // A pane hidden while its close settles must not remain a click target.
    app.terminal_close_state.hidden.insert(owner_card_id);
    let agent = app.browser_agent(browser).unwrap();
    assert_eq!(app.browser_agent_owner(agent), (None, None));
    app.terminal_close_state.hidden.remove(&owner_card_id);

    // Relaunched terminals match via `predecessor` and resolve live activity.
    let mut terminal_card = super::super::tests::terminal_card_state();
    let terminal_card_id = terminal_card.id;
    if let CardKind::Terminal(session) = &mut terminal_card.kind {
        session.predecessor = Some(owner_lineage);
    }
    {
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.retain(|c| c.id != owner_card_id);
        durable.cards.push(terminal_card);
    }
    app.sidebar_state.set_card_activity(
        terminal_card_id,
        crate::agent::Activity::new(Provider::Antigravity, crate::agent::ActivityState::Working),
    );
    let agent = app.browser_agent(browser).unwrap();
    assert_eq!(
        app.browser_agent_owner(agent),
        (Some(Provider::Antigravity), Some((terminal_card_id, true)))
    );

    // FocusOwner obeys modal and save navigation gates.
    let focus_msg = Message::BrowserAgent(Action::FocusOwner(terminal_card_id));
    assert!(super::super::routing::user_workspace_message_blocked_while_modal(&focus_msg));
    assert!(super::super::routing::workspace_navigation_blocked_during_save(&focus_msg));

    // Tooltip avoids repeating a provider already stated by the agent's name.
    assert_eq!(
        browser_agent_owner_tip("Ada", Some((owner_card_id, false)), Some(Provider::Codex))
            .as_deref(),
        Some("Opens its Codex chat")
    );
    assert_eq!(
        browser_agent_owner_tip("Codex", Some((owner_card_id, false)), Some(Provider::Codex))
            .as_deref(),
        Some("Opens its chat")
    );
    assert_eq!(
        browser_agent_owner_tip(
            "Codex chat",
            Some((owner_card_id, false)),
            Some(Provider::Codex)
        )
        .as_deref(),
        Some("Opens its chat")
    );
    assert_eq!(
        browser_agent_owner_tip("Codex chat", None, Some(Provider::Codex)),
        None
    );
    assert_eq!(
        browser_agent_owner_tip("Ada", None, Some(Provider::Codex)).as_deref(),
        Some("Codex")
    );
}

#[test]
fn a_hand_over_is_asked_for_once_and_never_for_an_ended_page() {
    let (mut app, _, browser) = app_with_agent_page(BrowserControl::Agent);
    drop(app.update_browser_agent(Action::SetControl {
        browser,
        control: BrowserControl::Person,
        pressed: false,
    }));
    assert_eq!(
        app.browser_agents.requested.get(&browser),
        Some(&BrowserControl::Person)
    );
    #[cfg(target_os = "linux")]
    assert!(
        app.browser_take_over_on_input(app.durable.cards[0].id)
            .is_none(),
        "a press while the take-over is on its way asks again for nothing"
    );

    // The daemon refused: the button works again and the person is told.
    drop(app.update_browser_agent(Action::ControlSet {
        browser,
        control: BrowserControl::Person,
        pressed: false,
        result: Err("the daemon is busy".into()),
    }));
    assert!(app.browser_agents.requested.is_empty());
    assert!(app.status.is_some());
    #[cfg(target_os = "linux")]
    assert!(
        app.browser_take_over_on_input(app.durable.cards[0].id)
            .is_some(),
        "after a refusal, the next press or key asks again"
    );

    // Granted: the edge that shows it clears the request.
    drop(app.update_browser_agent(Action::SetControl {
        browser,
        control: BrowserControl::Person,
        pressed: false,
    }));
    app.workspace_model.browser_agents[0].control = BrowserControl::Person;
    drop(app.settle_browser_agents());
    assert!(app.browser_agents.requested.is_empty());

    // Granted once the model already shows it: the answer clears it, since
    // no later edge would.
    drop(app.update_browser_agent(Action::SetControl {
        browser,
        control: BrowserControl::Agent,
        pressed: false,
    }));
    app.workspace_model.browser_agents[0].control = BrowserControl::Agent;
    app.browser_agents.seen = app.workspace_model.browser_agents.clone();
    drop(app.update_browser_agent(Action::ControlSet {
        browser,
        control: BrowserControl::Agent,
        pressed: false,
        result: Ok(()),
    }));
    assert!(app.browser_agents.requested.is_empty());

    let (mut app, _, browser) = app_with_agent_page(BrowserControl::Ended);
    drop(app.update_browser_agent(Action::SetControl {
        browser,
        control: BrowserControl::Person,
        pressed: false,
    }));
    assert!(app.browser_agents.requested.is_empty());
}

#[test]
fn a_hand_over_waits_before_recording_a_request_but_an_admitted_reply_settles() {
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    let take_over = || Action::SetControl {
        browser,
        control: BrowserControl::Person,
        pressed: false,
    };
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    drop(app.update_browser_agent(take_over()));
    assert!(app.browser_agents.requested.is_empty());
    assert!(app.status.is_some());
    #[cfg(target_os = "linux")]
    {
        assert!(app.browser_input_waits_for_workspace(card));
        assert!(app.browser_take_over_on_input(card).is_none());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = card;

    app.set_workspace_reopening(None);
    drop(app.update_browser_agent(take_over()));
    assert_eq!(
        app.browser_agents.requested.get(&browser),
        Some(&BrowserControl::Person)
    );

    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    app.workspace_model.browser_agents[0].control = BrowserControl::Person;
    drop(app.update_browser_agent(Action::ControlSet {
        browser,
        control: BrowserControl::Person,
        pressed: false,
        result: Ok(()),
    }));
    assert!(app.browser_agents.requested.is_empty());
    #[cfg(target_os = "linux")]
    assert!(!app.browser_input_waits_for_workspace(card));
}

#[cfg(target_os = "linux")]
#[test]
fn only_the_persons_press_in_a_page_the_agent_controls_takes_it_over() {
    let (app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    assert!(matches!(
        app.browser_take_over_on_input(card),
        Some(Message::BrowserAgent(Action::SetControl {
            browser: taken,
            control: BrowserControl::Person,
            pressed: true,
        })) if taken == browser
    ));
    for control in [BrowserControl::Person, BrowserControl::Ended] {
        let (app, card, _) = app_with_agent_page(control);
        assert!(app.browser_take_over_on_input(card).is_none());
    }
    // The person's own page has no one to take it from.
    let (mut app, card, _) = app_with_agent_page(BrowserControl::Agent);
    app.workspace_model.browser_agents.clear();
    assert!(app.browser_take_over_on_input(card).is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn popups_from_agent_pages_ask_the_daemon_or_are_blocked() {
    let url = Url::parse("https://example.test/popup").unwrap();
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    assert!(app.browser_agent_popup(card, url.clone()).is_some());
    assert!(!app.browser_agents.notices.contains_key(&browser));
    // An ended agent's page still runs in its profile: its popups are
    // blocked, not opened as the person's.
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Ended);
    assert!(app.browser_agent_popup(card, url.clone()).is_some());
    assert!(app.browser_agents.notices.contains_key(&browser));
    // The person's pages open popups as the person's.
    let (mut app, card, _) = app_with_agent_page(BrowserControl::Agent);
    app.workspace_model.browser_agents.clear();
    assert!(app.browser_agent_popup(card, url.clone()).is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn an_agent_popup_while_reopening_cannot_fall_through_to_the_persons_profile() {
    let url = Url::parse("https://example.test/popup").unwrap();
    let (mut app, card, _) = app_with_agent_page(BrowserControl::Agent);
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));

    let held = app
        .browser_agent_popup(card, url)
        .expect("agent popup handled");
    assert_eq!(held.units(), 0);
    assert!(app.status.is_some());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_popup_the_daemon_refuses_is_blocked_with_a_notice_that_retires() {
    use cosmic::iced::futures::StreamExt;
    let (mut app, _, browser) = app_with_agent_page(BrowserControl::Agent);
    let task = app.update_browser_agent(Action::PopupOpened {
        opener: browser,
        result: Err("the daemon is busy".into()),
    });
    assert!(app.browser_agents.notices.contains_key(&browser));
    assert_eq!(
        app.browser_agents.notices[&browser][0].text,
        "Blocked a popup from this page"
    );
    // Nothing opens in the person's profile: the task only retires the
    // notice.
    let mut messages = Vec::new();
    if let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) {
        while let Some(action) = stream.next().await {
            if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                messages.push(message);
            }
        }
    }
    let [Message::BrowserAgent(expired @ Action::NoticeExpired { .. })] = &messages[..] else {
        panic!("expected only the notice's expiry, got {messages:?}");
    };
    // A later refusal's notice outlives an earlier one's expiry.
    drop(app.update_browser_agent(Action::PopupOpened {
        opener: browser,
        result: Err("the daemon is busy".into()),
    }));
    drop(app.update_browser_agent(expired.clone()));
    assert!(app.browser_agents.notices.contains_key(&browser));
    let number = app.browser_agents.last_notice;
    drop(app.update_browser_agent(Action::NoticeExpired { browser, number }));
    assert!(!app.browser_agents.notices.contains_key(&browser));
}

#[cfg(target_os = "linux")]
#[test]
fn a_blocked_popup_says_when_its_agent_is_at_its_limit() {
    use crate::browser_agent::MAX_BROWSERS_PER_LINEAGE;
    let (mut app, _, browser) = app_with_agent_page(BrowserControl::Agent);
    let lineage = app.workspace_model.browser_agents[0].lineage;
    for _ in 1..MAX_BROWSERS_PER_LINEAGE {
        app.workspace_model.browser_agents.push(agent(
            BrowserId::new(),
            lineage,
            BrowserControl::Agent,
        ));
    }
    let limit = format!(
        "{}12 agent browser panes",
        crate::browser_agent::refusals::LIMIT
    );
    assert_eq!(
        app.blocked_popup_notice(browser, &limit),
        format!(
            "Blocked a popup: {} already has {MAX_BROWSERS_PER_LINEAGE} pages open. Close one to open more.",
            app.workspace_model.browser_agents[0].name
        )
    );
    // Below its own limit, the limit it met is every agent's together.
    app.workspace_model.browser_agents.truncate(1);
    assert_eq!(
        app.blocked_popup_notice(browser, &limit),
        format!(
            "Blocked a popup: agents already have {} pages open. Close one to open more.",
            crate::browser_agent::MAX_AGENT_BROWSERS
        )
    );
    // Another refusal isn't put down to a limit, however many are open.
    app.workspace_model.browser_agents.truncate(1);
    assert_eq!(
        app.blocked_popup_notice(browser, "the daemon is busy"),
        "Blocked a popup from this page"
    );
    let ended = crate::browser_agent::refusals::SESSION_CLOSED;
    assert_eq!(
        app.blocked_popup_notice(browser, ended),
        "Blocked a popup: the agent that opened this page has ended"
    );
}

/// The daemon refuses a popup as an invalid request, in a sentence of its
/// own: the notice still says why, from the failure the request produced.
#[cfg(target_os = "linux")]
#[test]
fn a_popup_refused_by_the_daemon_says_why_through_the_request_failure() {
    use crate::{browser_agent::refusals, control::ControlError, terminal_ipc::ProtocolErrorCode};
    let (mut app, _, browser) = app_with_agent_page(BrowserControl::Agent);
    let refused = |message: String| {
        Err(super::super::request_failure::Failure::control(
            ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message,
                retryable: false,
            },
            super::super::request_failure::Activity::ControlBrowser,
            false,
        ))
    };
    for (message, expected) in [
        (
            refusals::SESSION_CLOSED.to_owned(),
            "Blocked a popup: the agent that opened this page has ended".to_owned(),
        ),
        (
            format!("{}12 agent browser panes", refusals::LIMIT),
            format!(
                "Blocked a popup: agents already have {} pages open. Close one to open more.",
                crate::browser_agent::MAX_AGENT_BROWSERS
            ),
        ),
        (
            "database is locked".to_owned(),
            "Blocked a popup from this page".to_owned(),
        ),
    ] {
        drop(app.update_browser_agent(Action::PopupOpened {
            opener: browser,
            result: refused(message),
        }));
        assert_eq!(app.browser_agents.notices[&browser][0].text, expected);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_page_the_model_lists_as_an_agents_leaves_the_record_of_the_persons() {
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    let listed = std::mem::take(&mut app.workspace_model.browser_agents);
    app.browser_agents.recorded_persons(browser);
    assert_eq!(app.browser_pane_owner(card, browser), Owner::Person);
    app.workspace_model.browser_agents = listed;
    drop(app.settle_browser_agents());
    assert!(!app.browser_agents.known.persons.contains(&browser));
    assert!(app.browser_agents.known.agents.contains_key(&browser));
    assert!(matches!(
        app.browser_pane_owner(card, browser),
        Owner::Agent(_)
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn a_take_over_by_a_press_says_so_and_offers_the_page_back() {
    let (mut app, _, browser) = app_with_agent_page(BrowserControl::Agent);
    // By the button, or refused, it adds no notice: the indicator, or the
    // window's status, says it.
    for (pressed, result) in [(false, Ok(())), (true, Err("the daemon is busy".into()))] {
        drop(app.update_browser_agent(Action::ControlSet {
            browser,
            control: BrowserControl::Person,
            pressed,
            result,
        }));
        assert!(app.browser_agents.notices.is_empty());
    }
    drop(app.update_browser_agent(Action::ControlSet {
        browser,
        control: BrowserControl::Person,
        pressed: true,
        result: Ok(()),
    }));
    let texts = |app: &Cagents| {
        app.browser_agents.notices[&browser]
            .iter()
            .map(|notice| notice.text.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(texts(&app), ["You took over from Ada."]);
    assert!(app.browser_agents.notices[&browser][0].took_over);
    // What the page is refused next shows beside it, one refusal at a time,
    // and each leaves by itself.
    let took_over = app.browser_agents.last_notice;
    drop(app.show_notice(browser, "Blocked one".into()));
    drop(app.show_notice(browser, "Blocked another".into()));
    assert_eq!(texts(&app), ["You took over from Ada.", "Blocked another"]);
    drop(app.update_browser_agent(Action::NoticeExpired {
        browser,
        number: took_over,
    }));
    assert_eq!(texts(&app), ["Blocked another"]);
}

/// An agent's page in a running pane of the CEF engine, whose agent the
/// window has seen drive it.
#[cfg(target_os = "linux")]
fn running_agent_page() -> (Cagents, CardId, BrowserId) {
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    let profile = profile(app.workspace_model.browser_agents[0].lineage);
    run_page(&mut app, card, profile);
    drop(app.settle_browser_agents());
    (app, card, browser)
}

/// Runs `card`'s page in `profile`, or the person's.
#[cfg(target_os = "linux")]
pub(in crate::app) fn run_page(
    app: &mut Cagents,
    card: CardId,
    profile: Option<crate::browser::Profile>,
) {
    let page = Url::parse("https://example.test/").unwrap();
    app.cards.insert(
        card,
        CardRuntime::Browser(Box::new(BrowserRuntime {
            handle: crate::browser::BrowserHandle::fixture(),
            ime: None,
            lifecycle: crate::browser::BrowserLifecycle::Visible,
            address: BrowserAddress::location(&page),
            typing: None,
            address_error: false,
            unverified: false,
            cut_off: false,
            waiting: false,
            elsewhere: false,
            cursor: None,
            load_state: None,
            title: None,
            document: None,
            find: None,
            zoom: cagents_browser::zoom::FULL,
            dialog: None,
            driven: profile.is_some(),
            profile,
            agent_connected: false,
            opener: None,
            kept: None,
        })),
    );
}

/// The person's own page, running.
#[cfg(target_os = "linux")]
fn running_persons_page() -> (Cagents, CardId) {
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    app.workspace_model.browser_agents.clear();
    app.browser_agents.recorded_persons(browser);
    run_page(&mut app, card, None);
    drop(app.settle_browser_agents());
    drop(app.sync_chrome());
    (app, card)
}

#[cfg(target_os = "linux")]
fn report(app: &mut Cagents, card: CardId, event: crate::browser::BrowserEvent) {
    drop(app.handle_browser_event(card, event));
}

#[cfg(target_os = "linux")]
fn report_title(app: &mut Cagents, card: CardId, title: &str) {
    let title = Some(title.to_owned()).filter(|title| !title.is_empty());
    report(app, card, crate::browser::BrowserEvent::TitleChanged(title));
}

/// A page writes its own title, which can hold a message's subject or a
/// token: it is for the eyes at this window's tab.
#[cfg(target_os = "linux")]
#[test]
fn a_page_title_shows_in_its_tab_and_reaches_nothing_else() {
    let (mut app, card) = running_persons_page();
    let before = app.durable.clone();
    report_title(&mut app, card, "Reset code 4711");

    let chrome = &app.card_chrome[&card];
    assert_eq!(chrome.tab_title(), "Reset code 4711");
    // Each with the address, which the page can't write.
    for tab in [
        &chrome.tooltip,
        &chrome.focused_name,
        &chrome.unfocused_name,
    ] {
        assert!(tab.contains("Reset code 4711"), "{tab}");
        assert!(tab.contains("example.test"), "{tab}");
    }
    assert!(chrome.close_name.contains("Reset code 4711"));
    // A page that keeps changing its title, as one that counts its unread
    // messages, moves no tab.
    let width = chrome.title_width;
    report_title(&mut app, card, "(1) New message, and more");
    assert_eq!(app.card_chrome[&card].title_width, width);
    report_title(&mut app, card, "Reset code 4711");

    // What is saved, and so what is sent to the daemon, is untouched.
    assert_eq!(app.durable, before);
    assert!(!app.reported_title_save.cards.contains(&card));
    let state = app.card_state(card).unwrap();
    let pane = Pane::from_card(state, None).unwrap();
    // What names a pane elsewhere: the strip, the sidebar, notices and
    // dialogs, the switcher and the palette, the window and other clients.
    let strip = &app.workspace.card(card).unwrap().accessible_name;
    for name in [
        app.card_display_title(state),
        app.card_own_title(state),
        app.pane_row_title(state),
        &app.repository_chrome(state),
        &app.slot_card_title(card),
        &app.card_chrome[&card].title,
        strip,
        &app.core.window.header_title,
        pane.shown_title(),
    ] {
        assert_eq!(name, "example.test");
    }
    assert!(!app.card_chrome[&card].resize_name.contains("Reset code"));
    assert!(!format!("{:?} {:?}", app.durable, app.workspace_model).contains("Reset code"));

    // A name someone gave the pane shows over it.
    app.chrome_ui.user_titles.insert(card, "Mail".into());
    drop(app.sync_chrome());
    assert_eq!(app.card_chrome[&card].tab_title(), "Mail");
    app.chrome_ui.user_titles.remove(&card);
    drop(app.sync_chrome());
    assert_eq!(app.card_chrome[&card].tab_title(), "Reset code 4711");

    // It goes with the page that wrote it.
    app.cards.remove(&card);
    drop(app.sync_chrome());
    assert_eq!(app.card_chrome[&card].tab_title(), "example.test");
}

#[cfg(target_os = "linux")]
#[test]
fn only_a_page_known_to_be_the_persons_shows_its_title() {
    let (mut app, card, _) = running_agent_page();
    drop(app.sync_chrome());
    report_title(&mut app, card, "Reset code 4711");
    assert_eq!(app.card_chrome[&card].tab_title(), "Ada \u{b7} Browser");
    set_control(&mut app, BrowserControl::Person);
    drop(app.sync_chrome());
    assert_eq!(app.card_chrome[&card].tab_title(), "Ada \u{b7} Browser");

    // Whose it is isn't known yet.
    let (mut app, card, _) = app_with_agent_page(BrowserControl::Agent);
    app.workspace_model.browser_agents.clear();
    app.browser_agents.forget_registry();
    run_page(&mut app, card, None);
    drop(app.sync_chrome());
    report_title(&mut app, card, "Reset code 4711");
    assert_eq!(app.card_chrome[&card].tab_title(), "example.test");
}

#[cfg(target_os = "linux")]
#[test]
fn a_tab_shows_a_page_title_cleaned() {
    let (mut app, card) = running_persons_page();
    let long = "a".repeat(5_000);
    for (reported, shown) in [
        ("Docs", "Docs"),
        (" Two\nlines\u{7}\u{202e} \t here ", "Two lines here"),
        (&long, &long[..crate::names::MAX_CARD_NAME_CHARS]),
        ("example.test: Home", "example.test: Home"),
        ("", "example.test"),
        ("\u{202e}\u{200b}", "example.test"),
    ] {
        report_title(&mut app, card, reported);
        assert_eq!(app.card_chrome[&card].tab_title(), shown, "{reported}");
    }

    // A page without a title takes the last one's away.
    report_title(&mut app, card, "Docs");
    report_title(&mut app, card, "");
    assert_eq!(app.card_chrome[&card].tab_title(), "example.test");
    let to = Url::parse("http://localhost:5173/?token=s").unwrap();
    report(&mut app, card, crate::browser::BrowserEvent::UrlChanged(to));
    drop(app.sync_chrome());
    assert_eq!(app.card_chrome[&card].tab_title(), "localhost:5173");
    assert_eq!(app.card_state(card).unwrap().title, "localhost:5173");
}

/// Whatever names a page by its address reads what the pane last reported.
#[cfg(target_os = "linux")]
#[test]
fn a_page_with_a_very_long_address_is_named_by_its_site_everywhere() {
    use crate::browser::HostedPage;
    let first = "https://example.test/";
    let long = |start: &str| format!("{start}{}", "a".repeat(20_000));
    for (address, shown, site) in [
        (
            long("https://other.example/?q="),
            "https://other.example/",
            "other.example",
        ),
        (
            long("https://name:"),
            "about:blank",
            BrowserSession::UNSITED,
        ),
    ] {
        for agents in [false, true] {
            let (mut app, card) = if agents {
                let (app, card, _) = running_agent_page();
                (app, card)
            } else {
                running_persons_page()
            };
            app.browser_session_mut(card).unwrap().fidelity =
                BrowserRestoreFidelity::HistoryAndScroll;
            let profile = match &app.cards[&card] {
                CardRuntime::Browser(browser) => browser.profile.clone(),
                _ => unreachable!(),
            };
            let mut page = HostedPage::open(first);
            for sent in [
                HostedPage::address(first),
                HostedPage::history(&[first], 0),
                HostedPage::address(&address),
                HostedPage::document(),
                HostedPage::history(&[first, &address], 1),
            ] {
                for event in page.host_sends(sent) {
                    drop(app.update(Message::BrowserEvent {
                        card,
                        profile: profile.clone(),
                        event,
                    }));
                }
            }
            drop(app.sync_chrome());

            // The address bar, and what copying from it takes.
            let CardRuntime::Browser(browser) = &app.cards[&card] else {
                unreachable!()
            };
            assert_eq!(browser.address.editable_str(true), shown);
            assert!(!browser.address.as_str().contains("example.test"));
            // The system browser.
            let (_, opened) = app.browser_system_request(card).unwrap();
            assert_eq!(opened.as_str(), shown);
            // The saved name, and the tab of a page that is the person's.
            let state = app.card_state(card).unwrap();
            assert_eq!(state.title, site);
            if !agents {
                assert_eq!(app.card_chrome[&card].tab_title(), site);
            }
            // What the daemon tells the agent of its page.
            let pane = Pane::from_card(state, None).unwrap();
            let CardKind::Browser(told) = &pane.kind else {
                unreachable!()
            };
            assert_eq!(told.current_url.as_str(), shown);
            // What a restart reopens.
            let CardKind::Browser(session) = &state.kind else {
                unreachable!()
            };
            let saved = session.durable_descriptor();
            assert_eq!(saved.current_url.as_str(), shown);
            assert_eq!(saved.history[saved.history_index].as_str(), shown);
        }
    }
}

/// Earlier builds saved a page's title as its pane's.
#[cfg(target_os = "linux")]
#[test]
fn a_saved_page_title_gives_way_to_the_site_when_the_page_loads() {
    let (mut app, card) = running_persons_page();
    app.card_state_mut(card).unwrap().title = "Reset code 4711".into();
    let state = app.card_state(card).unwrap();
    assert_eq!(
        Pane::from_card(state, None).unwrap().shown_title(),
        "example.test"
    );
    let same = Url::parse("https://example.test/").unwrap();
    report(
        &mut app,
        card,
        crate::browser::BrowserEvent::UrlChanged(same),
    );
    assert_eq!(app.card_state(card).unwrap().title, "example.test");
}

#[cfg(target_os = "linux")]
fn set_control(app: &mut Cagents, control: BrowserControl) {
    app.workspace_model.browser_agents[0].control = control;
    drop(app.settle_browser_agents());
}

#[cfg(target_os = "linux")]
#[test]
fn a_page_its_agent_left_warns_of_the_agents_code_until_the_person_loads_it_anew() {
    use crate::browser::DocumentArrival::{Other, Reload, Typed};
    let (mut app, card, browser) = running_agent_page();
    assert_eq!(app.agent_code_warning(card, browser), None);
    // Taken over from any connection, not only by this window's request.
    set_control(&mut app, BrowserControl::Person);
    assert_eq!(
        app.agent_code_warning(card, browser).as_deref(),
        Some(
            "Code Ada ran on this page may still be running and could see what you type. Reload before entering anything private."
        )
    );
    assert_eq!(app.browser_agent_notices(card, browser).len(), 1);
    // A document the person didn't ask for may be the agent's code's own.
    for arrival in [Reload, Typed, Other] {
        app.browser_document_started(card, arrival);
    }
    assert!(app.agent_code_warning(card, browser).is_some());
    // Asking to reload isn't reloading: the page might never go.
    drop(app.update(Message::BrowserReload(card)));
    assert_eq!(
        app.browser_agents.lingering[&browser].map(|load| load.arrival),
        Some(Reload)
    );
    for arrival in [Typed, Other] {
        app.browser_document_started(card, arrival);
        assert!(app.agent_code_warning(card, browser).is_some());
    }
    app.browser_document_started(card, Reload);
    assert_eq!(app.agent_code_warning(card, browser), None);
    // The agent ending leaves its code too, and the page says it finished.
    set_control(&mut app, BrowserControl::Agent);
    set_control(&mut app, BrowserControl::Ended);
    assert_eq!(
        app.agent_code_warning(card, browser).as_deref(),
        Some(
            "Ada has finished, but code it ran on this page may still be running and could see what you type. Reload before entering anything private."
        )
    );
    // In another window the person may load anything in it, unseen here.
    drop(app.update(Message::BrowserReload(card)));
    app.browser_document_started(card, Reload);
    assert_eq!(app.agent_code_warning(card, browser), None);
    report(
        &mut app,
        card,
        crate::browser::BrowserEvent::Elsewhere(true),
    );
    // While it is there, this pane has no page to warn about.
    assert_eq!(app.agent_code_warning(card, browser), None);
    report(
        &mut app,
        card,
        crate::browser::BrowserEvent::Elsewhere(false),
    );
    assert!(app.agent_code_warning(card, browser).is_some());
    // An address the person opens ends it once its document arrives; a
    // link or going back doesn't.
    if let Some(CardRuntime::Browser(runtime)) = app.cards.get_mut(&card) {
        runtime.address = BrowserAddress::user_input("https://example.test/next".into());
    }
    drop(app.update(Message::BrowserNavigate(card)));
    app.browser_document_started(card, Other);
    assert!(app.agent_code_warning(card, browser).is_some());
    app.browser_document_started(card, Typed);
    assert_eq!(app.agent_code_warning(card, browser), None);
}

#[cfg(target_os = "linux")]
#[test]
fn a_reload_asked_while_the_agent_drives_leaves_the_warning_that_follows_it() {
    use crate::browser::DocumentArrival::Reload;
    let (mut app, card, browser) = running_agent_page();
    // The toolbar's reload takes the page over and reloads at once, before
    // the daemon has detached the agent, whose code may run in the new
    // document too.
    let task = app.update(Message::BrowserReload(card));
    assert!(app.browser_agents.lingering.is_empty());
    app.browser_document_started(card, Reload);
    drop(task);
    set_control(&mut app, BrowserControl::Person);
    assert_eq!(app.browser_agents.lingering[&browser], None);
    app.browser_document_started(card, Reload);
    assert!(app.agent_code_warning(card, browser).is_some());
}

#[cfg(target_os = "linux")]
#[test]
fn the_warning_holds_its_place_from_the_take_over_and_takes_in_its_notice() {
    let (mut app, card, browser) = running_agent_page();
    drop(app.update_browser_agent(Action::SetControl {
        browser,
        control: BrowserControl::Person,
        pressed: true,
    }));
    // Asked for, not yet granted: the row is already there.
    assert!(app.agent_code_warning(card, browser).is_some());
    assert_eq!(app.browser_agent_notices(card, browser).len(), 1);
    drop(app.update_browser_agent(Action::ControlSet {
        browser,
        control: BrowserControl::Person,
        pressed: true,
        result: Ok(()),
    }));
    set_control(&mut app, BrowserControl::Person);
    assert!(app.browser_agents.notices[&browser][0].took_over);
    // "You took over from Ada." begins the one row.
    assert_eq!(app.browser_agent_notices(card, browser).len(), 1);
    // Refused, the request leaves no row behind.
    let (mut app, card, browser) = running_agent_page();
    drop(app.update_browser_agent(Action::SetControl {
        browser,
        control: BrowserControl::Person,
        pressed: false,
    }));
    drop(app.update_browser_agent(Action::ControlSet {
        browser,
        control: BrowserControl::Person,
        pressed: false,
        result: Err("the daemon is busy".into()),
    }));
    assert_eq!(app.agent_code_warning(card, browser), None);
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_reload_or_a_closed_page_leaves_no_false_all_clear() {
    use crate::browser::DocumentArrival::Reload;
    let (mut app, card, browser) = running_agent_page();
    set_control(&mut app, BrowserControl::Person);
    // With no engine to reload it, the page keeps its warning.
    let runtime = app.cards.remove(&card);
    drop(app.update(Message::BrowserReload(card)));
    assert_eq!(app.browser_agents.lingering[&browser], None);
    if let Some(runtime) = runtime {
        app.cards.insert(card, runtime);
    }
    app.browser_document_started(card, Reload);
    assert!(app.agent_code_warning(card, browser).is_some());
    // Gone from the model, the page is forgotten, so a page that comes back
    // under its ID starts clean.
    app.workspace_model.browser_agents.clear();
    drop(app.settle_browser_agents());
    assert!(app.browser_agents.lingering.is_empty());
}

/// Browser pane `card` reports its history as `pages` of
/// `https://example.test/`, at entry `current`.
#[cfg(target_os = "linux")]
fn history(app: &mut Cagents, card: CardId, pages: &[&str], current: usize) {
    let entries = pages
        .iter()
        .map(|page| Url::parse(&format!("https://example.test/{page}")).unwrap())
        .collect();
    drop(app.handle_browser_event(
        card,
        crate::browser::BrowserEvent::HistoryChanged { entries, current },
    ));
}

/// An agent's page the person took over at its history's entry `current`
/// of `pages`, and reloaded.
#[cfg(target_os = "linux")]
fn reloaded_agent_page(pages: &[&str], current: usize) -> (Cagents, CardId, BrowserId) {
    use crate::browser::DocumentArrival::Reload;
    let (mut app, card, browser) = running_agent_page();
    history(&mut app, card, pages, current);
    set_control(&mut app, BrowserControl::Person);
    drop(app.update(Message::BrowserReload(card)));
    app.browser_document_started(card, Reload);
    assert_eq!(app.agent_code_warning(card, browser), None);
    (app, card, browser)
}

#[cfg(target_os = "linux")]
#[test]
fn going_back_or_forward_past_what_the_person_loaded_warns_again() {
    use crate::browser::DocumentArrival::{History, Other};
    // The agent went through two pages before this one.
    let (mut app, card, browser) = reloaded_agent_page(&["a", "b", "c"], 2);
    // The person follows a link and comes back: both pages are theirs.
    app.browser_document_started(card, Other);
    history(&mut app, card, &["a", "b", "c", "d"], 3);
    app.browser_document_started(card, History);
    history(&mut app, card, &["a", "b", "c", "d"], 2);
    assert_eq!(app.agent_code_warning(card, browser), None);
    // Further back is the agent's page, which the browser may bring back
    // from its cache, code and all, however the move was asked for.
    history(&mut app, card, &["a", "b", "c", "d"], 1);
    assert!(app.agent_code_warning(card, browser).is_some());
    // Handed back, the page is the agent's to go about again.
    set_control(&mut app, BrowserControl::Agent);
    history(&mut app, card, &["a", "b", "c", "d"], 0);
    assert_eq!(app.agent_code_warning(card, browser), None);
}

#[cfg(target_os = "linux")]
#[test]
fn a_frames_navigation_from_what_the_person_loaded_stays_theirs() {
    // The agent went to "d" and "e" and came back to "c", which the person
    // reloads: "d" and "e" stay ahead of it.
    let (mut app, card, browser) = reloaded_agent_page(&["a", "b", "c", "d", "e"], 2);
    // A link inside a frame adds an entry under the page's own address,
    // with no new document in the main frame, and drops the agent's.
    history(&mut app, card, &["a", "b", "c", "c"], 3);
    assert_eq!(app.agent_code_warning(card, browser), None);
    history(&mut app, card, &["a", "b", "c", "c", "c"], 4);
    assert_eq!(app.agent_code_warning(card, browser), None);
    // Back through the frame's entries to the reloaded page stays theirs.
    history(&mut app, card, &["a", "b", "c", "c", "c"], 2);
    assert_eq!(app.agent_code_warning(card, browser), None);
    // Before the reload is the agent's.
    history(&mut app, card, &["a", "b", "c", "c", "c"], 1);
    assert!(app.agent_code_warning(card, browser).is_some());
    // With nothing ahead of the reloaded page, the frame's entry grows the
    // list.
    let (mut app, card, browser) = reloaded_agent_page(&["a", "b", "c"], 2);
    history(&mut app, card, &["a", "b", "c", "c"], 3);
    assert_eq!(app.agent_code_warning(card, browser), None);
}

#[cfg(target_os = "linux")]
#[test]
fn stepping_forward_onto_the_agents_entries_warns_again() {
    for pages in [&["a", "b", "c", "d", "e"][..], &["a", "b", "c", "c"]] {
        let (mut app, card, browser) = reloaded_agent_page(pages, 2);
        // The list stays as the agent left it, even where its next entry
        // reads like one a frame would add.
        history(&mut app, card, pages, 3);
        assert!(app.agent_code_warning(card, browser).is_some(), "{pages:?}");
    }
    // With one entry ahead, the agent's page may rewrite its address as it
    // comes back, before the window hears of the step: the list then reads
    // as a frame's new entry would, so the page warns either way.
    for after in ["d2", "c"] {
        let (mut app, card, browser) = reloaded_agent_page(&["a", "b", "c", "d"], 2);
        history(&mut app, card, &["a", "b", "c", after], 3);
        assert!(app.agent_code_warning(card, browser).is_some(), "{after}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_page_that_replaced_the_reloaded_one_leaves_the_agents_entries_ahead() {
    use crate::browser::DocumentArrival::{History, Other};
    // The reloaded page sends the person on with `location.replace`.
    for pages in [&["a", "b", "c"][..], &["a", "b", "c", "d"]] {
        let (mut app, card, browser) = reloaded_agent_page(pages, 1);
        let mut replaced = pages.to_vec();
        replaced[1] = "b2";
        app.browser_document_started(card, Other);
        history(&mut app, card, &replaced, 1);
        assert_eq!(app.agent_code_warning(card, browser), None);
        // Forward from there is still the agent's page.
        app.browser_document_started(card, History);
        history(&mut app, card, &replaced, 2);
        assert!(app.agent_code_warning(card, browser).is_some());
        // So it is when the window hears of both at once.
        let (mut app, card, browser) = reloaded_agent_page(pages, 1);
        app.browser_document_started(card, Other);
        history(&mut app, card, &replaced, 2);
        assert!(app.agent_code_warning(card, browser).is_some());
    }
    // A link takes the place of the one entry ahead, and is the person's:
    // also to the address that stood there, or from a page that rewrote its
    // own while it loaded.
    for after in [["a", "b", "d"], ["a", "b", "c"], ["a", "b2", "d"]] {
        let (mut app, card, browser) = reloaded_agent_page(&["a", "b", "c"], 1);
        app.browser_document_started(card, Other);
        history(&mut app, card, &after, 2);
        assert_eq!(app.agent_code_warning(card, browser), None, "{after:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn typing_an_address_with_optimistic_history_clears_and_keeps_clear_of_the_warning() {
    use crate::browser::DocumentArrival::Typed;
    // After takeover at [a], typing `b` publishes [a, b] at index 1 ahead of
    // DocumentStarted(Typed); committing `b` must clear the warning and stay
    // clear when post-commit history repeats [a, b] at index 1.
    let (mut app, card, browser) = running_agent_page();
    history(&mut app, card, &["a"], 0);
    set_control(&mut app, BrowserControl::Person);
    if let Some(CardRuntime::Browser(runtime)) = app.cards.get_mut(&card) {
        runtime.address = BrowserAddress::user_input("https://example.test/b".into());
    }
    drop(app.update(Message::BrowserNavigate(card)));
    // Optimistic history published by the engine on FreshNavigate.
    history(&mut app, card, &["a", "b"], 1);
    app.browser_document_started(card, Typed);
    assert_eq!(app.agent_code_warning(card, browser), None);
    // Post-commit history from on_load_start repeats [a, b] at index 1.
    history(&mut app, card, &["a", "b"], 1);
    assert_eq!(app.agent_code_warning(card, browser), None);
    // Stepping back onto the agent's `a` warns again.
    history(&mut app, card, &["a", "b"], 0);
    assert!(app.agent_code_warning(card, browser).is_some());

    // On a clean page with one agent forward entry ahead ([a, b], at 0),
    // typing `c` publishes [a, c] at index 1 ahead of DocumentStarted(Typed);
    // it must stay clean rather than warning as a forward step onto `b`.
    let (mut app, card, browser) = reloaded_agent_page(&["a", "b"], 0);
    if let Some(CardRuntime::Browser(runtime)) = app.cards.get_mut(&card) {
        runtime.address = BrowserAddress::user_input("https://example.test/c".into());
    }
    drop(app.update(Message::BrowserNavigate(card)));
    history(&mut app, card, &["a", "c"], 1);
    assert_eq!(app.agent_code_warning(card, browser), None);
    app.browser_document_started(card, Typed);
    history(&mut app, card, &["a", "c"], 1);
    assert_eq!(app.agent_code_warning(card, browser), None);
}

#[cfg(target_os = "linux")]
#[test]
fn a_popup_beside_a_page_that_warns_warns_too() {
    let (mut app, card, browser) = running_agent_page();
    set_control(&mut app, BrowserControl::Person);
    let ada = app.workspace_model.browser_agents[0].lineage;
    // A popup of the page the person has, and a page of another agent's
    // the person has, opening as the window looks.
    let popup = BrowserId::new();
    let other = BrowserId::new();
    let mut cards: Vec<CardState> = app.durable.cards.iter().cloned().collect();
    cards.extend([browser_card(popup), browser_card(other)]);
    app.durable = Arc::new(WorkspaceState {
        cards: cards.into(),
        focused: Some(card),
        ..WorkspaceState::default()
    });
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace_model
        .browser_agents
        .push(agent(popup, ada, BrowserControl::Person));
    app.workspace_model
        .browser_agents
        .push(agent(other, lineage(), BrowserControl::Person));
    drop(app.settle_browser_agents());
    assert!(app.browser_agents.lingering.contains_key(&browser));
    assert!(app.browser_agents.lingering.contains_key(&popup));
    assert!(!app.browser_agents.lingering.contains_key(&other));
}

#[cfg(target_os = "linux")]
#[test]
fn a_copy_of_an_agents_page_is_the_persons_and_opens_blank() {
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    drop(app.settle_browser_agents());
    let CardKind::Browser(source) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    let source = source.clone();
    let copy_of = |app: &mut Cagents, from_card: CardId, from: &BrowserSession| {
        let mut copy = from.clone();
        let card = CardId::new();
        copy.id = BrowserId::new();
        app.copy_browser_session(card, from_card, from.id, &mut copy);
        let (_, draft) = app.browser_start(card, &copy, None);
        (copy, draft)
    };

    let (copy, draft) = copy_of(&mut app, card, &source);
    assert_eq!(copy.current_url.as_str(), crate::browser_agent::BLANK_PAGE);
    assert_eq!(copy.history, [copy.current_url.clone()]);
    assert_eq!(copy.history_index, 0);
    assert_eq!(draft.as_ref(), Some(&source.current_url));
    assert!(app.browser_agents.known.persons.contains(&copy.id));
    assert!(
        !app.browser_agents.known.persons.contains(&browser),
        "the agent's page is never recorded as the person's"
    );

    // Reopened once its agent is gone from the model, it still opens blank:
    // the window recorded it as an agent's while it held the pane.
    app.workspace_model.browser_agents.clear();
    drop(app.settle_browser_agents());
    assert!(matches!(
        app.browser_pane_owner(card, browser),
        Owner::Agent(_)
    ));
    let (reopened, _) = copy_of(&mut app, card, &source);
    assert_eq!(
        reopened.current_url.as_str(),
        crate::browser_agent::BLANK_PAGE
    );

    // A copy of the person's own page is the page as it is.
    let mut mine = copy.clone();
    mine.current_url = Url::parse("https://example.test/mine").unwrap();
    let (kept, draft) = copy_of(&mut app, CardId::new(), &mine);
    assert_eq!(kept.current_url, mine.current_url);
    assert!(draft.is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn a_copy_of_a_page_whose_owner_is_unknown_opens_blank() {
    let (mut app, card, _) = app_with_agent_page(BrowserControl::Agent);
    // Without the daemon, nothing says whose the pane is.
    app.workspace_model.browser_agents.clear();
    app.browser_agents.forget_registry();
    let CardKind::Browser(source) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    let source = source.clone();
    assert_eq!(app.browser_pane_owner(card, source.id), Owner::Unknown);
    let copy_now = |app: &mut Cagents| {
        let mut copy = source.clone();
        copy.id = BrowserId::new();
        app.copy_browser_session(CardId::new(), card, source.id, &mut copy);
        copy.current_url
    };
    assert_eq!(
        copy_now(&mut app).as_str(),
        crate::browser_agent::BLANK_PAGE
    );

    // Nor once the person opened it blank: what it shows is the person's,
    // but whose its page is is still unknown.
    open_blank(&mut app, card);
    let CardKind::Browser(saved) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    assert_eq!(saved.current_url, source.current_url, "nothing is saved");
    assert_eq!(
        copy_now(&mut app).as_str(),
        crate::browser_agent::BLANK_PAGE
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_pane_opened_blank_keeps_where_the_person_went_once_it_is_known_to_be_theirs() {
    let (mut app, card, _) = app_with_agent_page(BrowserControl::Agent);
    app.workspace_model.browser_agents.clear();
    app.browser_agents.forget_registry();
    open_blank(&mut app, card);
    let CardKind::Browser(saved) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    let (saved, browser) = (saved.clone(), saved.id);
    let (started, draft) = app.browser_start(card, &saved, None);
    assert_eq!(
        started.current_url.as_str(),
        crate::browser_agent::BLANK_PAGE
    );
    assert_eq!(draft, Some(saved.current_url.clone()));
    // Only the person's profile runs the stand-in.
    let elsewhere = profile(lineage()).unwrap();
    let (agents, draft) = app.browser_start(card, &saved, Some(&elsewhere));
    assert_eq!(
        (agents.current_url, draft),
        (saved.current_url.clone(), None)
    );
    // The draft is offered until a start succeeds, not at every start.
    assert!(app.browser_start(card, &saved, None).1.is_some());
    app.browser_started(card);
    assert_eq!(app.browser_start(card, &saved, None).1, None);

    // Its page's title is the person's page's, which the card doesn't save.
    drop(app.handle_browser_event(
        card,
        crate::browser::BrowserEvent::TitleChanged(Some("Inbox (3)".into())),
    ));
    assert_ne!(app.card_state(card).unwrap().title, "Inbox (3)");

    let inbox = Url::parse("https://person.example/inbox").unwrap();
    app.browser_session_mut(card).unwrap().current_url = inbox.clone();
    let CardKind::Browser(still) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    assert_eq!(still.current_url, saved.current_url);

    app.browser_agents.recorded_persons(browser);
    drop(app.settle_browser_agents());
    let CardKind::Browser(now) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    let now = now.clone();
    assert_eq!(now.current_url, inbox);
    assert_eq!(app.browser_start(card, &now, None).0.current_url, inbox);
}

#[cfg(target_os = "linux")]
#[test]
fn a_page_reported_from_another_profile_than_its_owners_is_not_saved() {
    use crate::browser::BrowserEvent;
    let (mut app, card, _) = app_with_agent_page(BrowserControl::Agent);
    drop(app.settle_browser_agents());
    let agents = app.workspace_model.browser_agents[0].lineage;
    let url = BrowserEvent::UrlChanged(Url::parse("https://person.example/").unwrap());
    // Its last reports from the person's profile, where it ran before the
    // window knew it was the agent's.
    assert!(app.browser_event_is_stale(card, None, &url));
    assert!(!app.browser_event_is_stale(card, profile(agents).as_ref(), &url));
    let other = profile(lineage());
    assert!(app.browser_event_is_stale(card, other.as_ref(), &url));
    // What doesn't report the page is never stale.
    assert!(!app.browser_event_is_stale(
        card,
        None,
        &BrowserEvent::LifecycleChanged(crate::browser::BrowserLifecycle::Visible)
    ));
    // While the window can't tell whose the page is, the pane's runtime
    // stays the one it has, whichever profile that is.
    app.workspace_model.browser_agents.clear();
    app.browser_agents.known.agents.clear();
    app.browser_agents.forget_registry();
    assert_eq!(
        app.browser_pane_owner(card, browser_of(&app, card)),
        Owner::Unknown
    );
    assert!(!app.browser_event_is_stale(card, None, &url));
    assert!(!app.browser_event_is_stale(card, profile(agents).as_ref(), &url));
}

#[cfg(target_os = "linux")]
fn browser_of(app: &Cagents, card: CardId) -> BrowserId {
    let CardKind::Browser(session) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    session.id
}

#[cfg(target_os = "linux")]
#[test]
fn only_what_the_window_knows_for_certain_is_recorded_as_the_persons() {
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    app.workspace_model.browser_agents.clear();
    app.browser_agents.known_through(3);
    app.cards.insert(card, CardRuntime::Loading);
    // In no view, it loads as the person's, but a later start without the
    // daemon mustn't take that for granted.
    assert_eq!(app.browser_launch(card), Launch::Open(None));
    assert!(!app.browser_agents.known.persons.contains(&browser));
    // Shown in a view whose edges the window has all seen, it is.
    let (model, sequences) = shown(app.card_state(card).unwrap(), 3);
    app.workspace_model.views = model.views;
    app.shared_views.view_sequences = sequences;
    assert_eq!(app.browser_launch(card), Launch::Open(None));
    assert!(app.browser_agents.known.persons.contains(&browser));
}

#[cfg(target_os = "linux")]
#[test]
fn a_pane_opened_blank_that_proves_an_agents_reopens_at_its_page_in_the_agents_profile() {
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    let listed = std::mem::take(&mut app.workspace_model.browser_agents);
    app.browser_agents.forget_registry();
    open_blank(&mut app, card);
    let CardKind::Browser(saved) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    let saved = saved.clone();
    // The person browses in the stand-in meanwhile.
    app.browser_session_mut(card).unwrap().current_url =
        Url::parse("https://person.example/inbox").unwrap();

    // The daemon is back, and lists it as the agent's.
    app.workspace_model.browser_agents = listed;
    app.browser_agents.known_through(1);
    drop(app.settle_browser_agents());
    assert!(!app.browser_agents.standing_in.contains_key(&card));
    assert!(app.browser_agents.unloaded.is_empty());
    let agents = profile(lineage_of(&app, browser));
    assert_eq!(app.browser_launch(card), Launch::Open(agents.clone()));
    let (started, draft) = app.browser_start(card, &saved, agents.as_ref());
    assert_eq!((started, draft), (saved.clone(), None));
    // Nothing the person did in the stand-in reached the agent's page.
    let CardKind::Browser(kept) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    assert_eq!(*kept, saved);
    assert!(!app.browser_agents.known.persons.contains(&browser));
}

#[cfg(target_os = "linux")]
fn lineage_of(app: &Cagents, browser: BrowserId) -> Lineage {
    app.workspace_model
        .browser_agents
        .iter()
        .find(|agent| agent.browser == browser)
        .unwrap()
        .lineage
}

/// Has the person open browser pane `card`, waiting for the daemon, blank.
#[cfg(target_os = "linux")]
fn open_blank(app: &mut Cagents, card: CardId) {
    app.cards.insert(card, CardRuntime::Loading);
    assert_eq!(app.browser_launch(card), Launch::Wait);
    drop(app.update_browser_agent(Action::OpenBlank { card }));
    assert!(app.browser_agents.standing_in.contains_key(&card));
}

#[cfg(target_os = "linux")]
#[test]
fn a_refused_address_says_what_was_blocked() {
    assert_eq!(
        refusal_notice("chrome", false),
        "Blocked an address (chrome:): an agent's page opens only web pages and local files"
    );
    assert_eq!(
        refusal_notice("", true),
        "Blocked a window: an agent's page opens only web pages and local files"
    );
    assert_eq!(
        refusal_notice("file", true),
        "Blocked a window (file:): an agent's page opens only files on this computer, and never from a web page"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_repeated_refusal_shows_one_notice_until_the_last_expires() {
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    drop(app.browser_navigation_refused(card, "file", false));
    let first = app.browser_agents.last_notice;
    drop(app.browser_navigation_refused(card, "file", false));
    assert_eq!(app.browser_agents.notices[&browser].len(), 1);
    // The first's expiry leaves the repeat showing.
    drop(app.update_browser_agent(Action::NoticeExpired {
        browser,
        number: first,
    }));
    assert!(app.browser_agents.notices.contains_key(&browser));
    let number = app.browser_agents.last_notice;
    drop(app.update_browser_agent(Action::NoticeExpired { browser, number }));
    assert!(!app.browser_agents.notices.contains_key(&browser));
}

#[cfg(target_os = "linux")]
#[test]
fn a_refused_take_over_holds_input_until_the_page_is_the_persons() {
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    drop(app.settle_browser_agents());
    let ask = |app: &mut Cagents| {
        drop(app.update_browser_agent(Action::SetControl {
            browser,
            control: BrowserControl::Person,
            pressed: true,
        }));
    };
    let refuse = |app: &mut Cagents| {
        drop(app.update_browser_agent(Action::ControlSet {
            browser,
            control: BrowserControl::Person,
            pressed: true,
            result: Err("the disk is full".into()),
        }));
    };
    ask(&mut app);
    assert!(
        !app.browser_holds_input(card),
        "the first press goes through"
    );
    refuse(&mut app);
    assert!(app.browser_holds_input(card));
    assert!(app.browser_take_over_on_input(card).is_some());

    // The next key asks only after a pause, and is held while it waits.
    ask(&mut app);
    assert!(app.browser_agents.requested.is_empty());
    *app.browser_agents.refused.get_mut(&browser).unwrap() -= TAKE_OVER_PAUSE;
    ask(&mut app);
    assert!(app.browser_agents.requested.contains_key(&browser));
    assert!(app.browser_holds_input(card));
    refuse(&mut app);
    let key = NoticeKey::BrowserTakeOver(browser);
    assert!(app.notice_stands(key.clone()));

    app.workspace_model.browser_agents[0].control = BrowserControl::Person;
    assert!(!app.browser_holds_input(card));
    drop(app.settle_browser_agents());
    assert!(app.browser_agents.refused.is_empty());
    assert!(!app.notice_stands(key.clone()));

    // An agent that goes takes the refusal with it.
    app.workspace_model.browser_agents[0].control = BrowserControl::Agent;
    drop(app.settle_browser_agents());
    ask(&mut app);
    refuse(&mut app);
    assert!(app.browser_holds_input(card));
    app.workspace_model.browser_agents.clear();
    drop(app.settle_browser_agents());
    assert!(!app.browser_holds_input(card));
    assert!(app.browser_agents.refused.is_empty());
    assert!(!app.notice_stands(key));
}

#[test]
fn a_take_over_the_model_shows_is_not_called_failed() {
    let (mut app, _, browser) = app_with_agent_page(BrowserControl::Agent);
    drop(app.update_browser_agent(Action::SetControl {
        browser,
        control: BrowserControl::Person,
        pressed: false,
    }));
    app.workspace_model.browser_agents[0].control = BrowserControl::Person;
    drop(app.update_browser_agent(Action::ControlSet {
        browser,
        control: BrowserControl::Person,
        pressed: false,
        result: Err("the pane could not be read".into()),
    }));
    assert!(app.status.is_none());
    assert!(app.browser_agents.requested.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn the_chip_shows_an_agent_connected_while_its_engine_says_so() {
    let (mut app, card, _) = running_agent_page();
    assert!(!app.browser_agent_connected(card));
    drop(app.handle_browser_event(card, crate::browser::BrowserEvent::AgentConnected(true)));
    assert!(app.browser_agent_connected(card));
    drop(app.handle_browser_event(card, crate::browser::BrowserEvent::AgentConnected(false)));
    assert!(!app.browser_agent_connected(card));
}

#[test]
fn browser_agent_label_never_falls_back_to_bare_browser() {
    assert_eq!(browser_agent_label("Researcher"), "Researcher · Browser");
    for unusable in ["", "   ", "\u{200e}", "\u{0007}", "\n\t"] {
        assert_eq!(
            browser_agent_label(unusable),
            "An agent · Browser",
            "{unusable:?}"
        );
    }
}

/// Lists `card` in a view whose pane for it is at `url`, where another window
/// went, and has the window take that in.
#[cfg(target_os = "linux")]
fn goes_elsewhere_in_another_window(app: &mut Cagents, card: CardId, url: &Url) {
    let mut pane = Pane::from_card(app.card_state(card).unwrap(), None).unwrap();
    let CardKind::Browser(session) = &mut pane.kind else {
        unreachable!()
    };
    session.current_url = url.clone();
    session.history.push(url.clone());
    session.history_index = session.history.len() - 1;
    let channel = crate::model::ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            id: channel,
            project_id: crate::model::ProjectId::new(),
            title: "Preview".into(),
            title_source: Default::default(),
            ordinal: 1,
            shared: true,
            cards: vec![card],
            focused: None,
            checkout: None,
        });
    let mut view = View::empty(channel);
    view.panes.push(pane);
    drop(app.project_shared_view(&view, &HashSet::from([card])));
}

/// Where the engine was told since the last look that `card`'s tab went.
#[cfg(target_os = "linux")]
fn follows(app: &Cagents, card: CardId) -> Vec<Url> {
    let Some(CardRuntime::Browser(browser)) = app.cards.get(&card) else {
        panic!("the pane must not open its page again");
    };
    std::iter::from_fn(|| browser.handle.mailbox.try_recv())
        .filter_map(|command| match command {
            crate::browser::Command::Follow { url, .. } => Some(url),
            _ => None,
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn saved_url(app: &Cagents, card: CardId) -> Url {
    match &app.card_state(card).unwrap().kind {
        CardKind::Browser(session) => session.current_url.clone(),
        _ => unreachable!(),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_page_stays_where_it_is_while_another_window_goes_on_with_its_tab() {
    use crate::browser::BrowserEvent;
    let (mut app, card) = running_persons_page();
    let here = saved_url(&app, card);
    let mailbox = |app: &Cagents| match app.cards.get(&card) {
        Some(CardRuntime::Browser(browser)) => std::sync::Arc::as_ptr(&browser.handle.mailbox),
        _ => panic!("the page must keep running"),
    };
    let page = mailbox(&app);

    let there = Url::parse("https://other.test/plan").unwrap();
    goes_elsewhere_in_another_window(&mut app, card, &there);
    assert_eq!(mailbox(&app), page, "it is the same page");
    assert_eq!(saved_url(&app, card), there);
    assert_eq!(app.browser_session(card).unwrap().current_url, here);

    // The page says again where it is, which sends no window back there.
    report(&mut app, card, BrowserEvent::UrlChanged(here.clone()));
    assert_eq!(saved_url(&app, card), there);

    // Once it hibernates, it follows the tab, which its engine did not while
    // the page was open.
    assert_eq!(follows(&app, card), [there.clone()]);
    report(
        &mut app,
        card,
        BrowserEvent::LifecycleChanged(crate::browser::BrowserLifecycle::Hibernated),
    );
    assert_eq!(follows(&app, card), [there.clone()]);
    let CardKind::Browser(shared) = app.card_state(card).unwrap().kind.clone() else {
        unreachable!()
    };
    report(&mut app, card, BrowserEvent::Followed);
    assert_eq!(app.browser_session(card), Some(&shared));
    let Some(CardRuntime::Browser(browser)) = app.cards.get(&card) else {
        unreachable!()
    };
    assert_eq!(browser.address.editable_str(true), there.as_str());

    // The person goes on in this window, and the tab with them.
    let next = Url::parse("https://example.test/next").unwrap();
    report(&mut app, card, BrowserEvent::UrlChanged(next.clone()));
    assert_eq!(saved_url(&app, card), next);
    assert!(app.browser_own_session(card).is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn a_page_another_window_comes_back_to_is_the_saved_one_again() {
    let (mut app, card) = running_persons_page();
    let CardKind::Browser(here) = app.card_state(card).unwrap().kind.clone() else {
        unreachable!()
    };
    let mut there = here.clone();
    there.current_url = Url::parse("https://other.test/").unwrap();
    assert!(app.keep_browser_page(card, &here, &there));
    assert_eq!(app.browser_own_session(card), Some(&here));
    assert!(app.keep_browser_page(card, &there, &here));
    assert!(app.browser_own_session(card).is_none());

    // Without a page there is nothing to keep, and it opens where the tab is.
    app.cards.insert(card, CardRuntime::Loading);
    assert!(!app.keep_browser_page(card, &here, &there));
}

/// The page's new address can come before the word that it left, and its
/// engine follows only a page it knows to be elsewhere.
#[cfg(target_os = "linux")]
#[test]
fn an_agents_page_that_left_is_followed_again_once_it_is_known() {
    use crate::browser::BrowserEvent;
    let (mut app, card, _) = running_agent_page();
    let there = Url::parse("https://other.test/plan").unwrap();
    goes_elsewhere_in_another_window(&mut app, card, &there);
    assert_eq!(follows(&app, card), [there.clone()]);
    report(&mut app, card, BrowserEvent::Elsewhere(true));
    assert_eq!(follows(&app, card), [there.clone()]);
    report(&mut app, card, BrowserEvent::Followed);
    assert_eq!(app.browser_session(card).unwrap().current_url, there);
}

/// A page this window never saw its agent leave has no warning to bring back.
#[cfg(target_os = "linux")]
#[test]
fn a_page_that_never_warned_comes_back_without_a_warning() {
    use crate::browser::BrowserEvent;
    let (mut app, card, browser) = app_with_agent_page(BrowserControl::Ended);
    let profile = profile(app.workspace_model.browser_agents[0].lineage);
    run_page(&mut app, card, profile);
    drop(app.settle_browser_agents());
    report(&mut app, card, BrowserEvent::Elsewhere(true));
    report(&mut app, card, BrowserEvent::Elsewhere(false));
    assert_eq!(app.agent_code_warning(card, browser), None);
}
