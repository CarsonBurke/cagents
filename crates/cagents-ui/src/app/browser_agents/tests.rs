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

#[test]
fn a_pane_is_an_agents_only_once_the_window_knows_its_owners_as_new_as_its_view() {
    let browser = BrowserId::new();
    let card = browser_card(browser);
    let (mut model, sequences) = shown(&card, 7);

    // Before any model, a restored pane may be an agent's the window
    // hasn't heard of yet, unless the daemon has no model to give.
    assert_eq!(
        owner(&model, None, &sequences, false, card.id, browser),
        Owner::Unknown
    );
    assert_eq!(
        owner(&model, None, &sequences, true, card.id, browser),
        Owner::Person
    );
    // A receipt or a scoped read showed the view as of sequence 7, ahead of
    // the edges that list agent panes: the edge that inserted the pane may
    // not have arrived.
    assert_eq!(
        owner(&model, Some(5), &sequences, false, card.id, browser),
        Owner::Unknown
    );
    // The edges caught up and listed no agent for it.
    assert_eq!(
        owner(&model, Some(7), &sequences, false, card.id, browser),
        Owner::Person
    );
    // A pane only this window holds is one the person opened here.
    let local = browser_card(BrowserId::new());
    let CardKind::Browser(session) = &local.kind else {
        unreachable!()
    };
    assert_eq!(
        owner(&model, Some(0), &sequences, false, local.id, session.id),
        Owner::Person
    );
    // Listed, it is the agent's whatever the sequences say.
    let lineage = lineage();
    model
        .browser_agents
        .push(agent(browser, lineage, BrowserControl::Agent));
    for through in [None, Some(5), Some(7)] {
        assert_eq!(
            owner(&model, through, &sequences, false, card.id, browser),
            Owner::Agent(lineage)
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
fn the_indicator_says_who_acts_and_offers_the_other_hand_over() {
    assert_eq!(
        indicator("Ada", BrowserControl::Agent),
        Indicator {
            label: "Opened by Ada".into(),
            action: Some(("Take over".into(), BrowserControl::Person)),
        }
    );
    assert_eq!(
        indicator("Ada", BrowserControl::Person),
        Indicator {
            label: "You have control".into(),
            action: Some(("Return to Ada".into(), BrowserControl::Agent)),
        }
    );
    assert_eq!(
        indicator("Ada", BrowserControl::Ended),
        Indicator {
            label: "Opened by Ada".into(),
            action: None,
        }
    );
    let long = "a".repeat(INDICATOR_NAME + 5);
    assert_eq!(
        indicator(&long, BrowserControl::Ended).label,
        format!("Opened by {}…", "a".repeat(INDICATOR_NAME))
    );
}

#[cfg(feature = "integrated-browser")]
#[test]
fn an_agents_page_opens_only_in_its_own_profile() {
    let lineage = lineage();
    let profile = profile(lineage).unwrap();
    assert_eq!(profile.as_str(), lineage.0.as_uuid().simple().to_string());
    assert_eq!(
        launch(Owner::Agent(lineage), true),
        Launch::Open(Some(profile))
    );
    // Servo has one profile for every page.
    assert_eq!(launch(Owner::Agent(lineage), false), Launch::Unsupported);
    assert_eq!(launch(Owner::Person, false), Launch::Open(None));
    assert_eq!(launch(Owner::Unknown, true), Launch::Wait);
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
    assert_eq!(app.card_display_title(&state), browser_host::TITLE);
    assert!(app.browser_agent_indicator(card, browser).is_none());
}

#[test]
fn a_hand_over_is_asked_for_once_and_never_for_an_ended_page() {
    let (mut app, _, browser) = app_with_agent_page(BrowserControl::Agent);
    drop(app.update_browser_agent(Action::SetControl {
        browser,
        control: BrowserControl::Person,
    }));
    assert_eq!(
        app.browser_agents.requested.get(&browser),
        Some(&BrowserControl::Person)
    );
    #[cfg(feature = "integrated-browser")]
    assert!(
        app.browser_take_over_on_input(app.durable.cards[0].id)
            .is_none(),
        "a press while the take-over is on its way asks again for nothing"
    );

    // The daemon refused: the button works again and the person is told.
    drop(app.update_browser_agent(Action::ControlSet {
        browser,
        control: BrowserControl::Person,
        result: Err("the daemon is busy".into()),
    }));
    assert!(app.browser_agents.requested.is_empty());
    assert!(app.status.is_some());
    #[cfg(feature = "integrated-browser")]
    assert!(
        app.browser_take_over_on_input(app.durable.cards[0].id)
            .is_none(),
        "after a refusal, only the button asks again"
    );

    // Granted: the edge that shows it clears the request.
    drop(app.update_browser_agent(Action::SetControl {
        browser,
        control: BrowserControl::Person,
    }));
    app.workspace_model.browser_agents[0].control = BrowserControl::Person;
    drop(app.settle_browser_agents());
    assert!(app.browser_agents.requested.is_empty());

    let (mut app, _, browser) = app_with_agent_page(BrowserControl::Ended);
    drop(app.update_browser_agent(Action::SetControl {
        browser,
        control: BrowserControl::Person,
    }));
    assert!(app.browser_agents.requested.is_empty());
}

#[cfg(feature = "integrated-browser")]
#[test]
fn only_the_persons_press_in_a_page_the_agent_controls_takes_it_over() {
    let (app, card, browser) = app_with_agent_page(BrowserControl::Agent);
    assert!(matches!(
        app.browser_take_over_on_input(card),
        Some(Message::BrowserAgent(Action::SetControl {
            browser: taken,
            control: BrowserControl::Person,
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

#[cfg(feature = "integrated-browser")]
#[test]
fn popups_from_pages_an_agent_still_has_ask_the_daemon() {
    let url = Url::parse("https://example.test/popup").unwrap();
    let (app, card, _) = app_with_agent_page(BrowserControl::Agent);
    assert!(app.browser_agent_popup(card, url.clone()).is_some());
    // The person's pages and ended ones open popups as the person's.
    let (app, card, _) = app_with_agent_page(BrowserControl::Ended);
    assert!(app.browser_agent_popup(card, url.clone()).is_none());
    let (mut app, card, _) = app_with_agent_page(BrowserControl::Agent);
    app.workspace_model.browser_agents.clear();
    assert!(app.browser_agent_popup(card, url.clone()).is_none());
}

#[cfg(feature = "integrated-browser")]
#[tokio::test(flavor = "current_thread")]
async fn a_popup_the_daemon_refuses_opens_as_the_persons() {
    use cosmic::iced::futures::StreamExt;
    let url = Url::parse("https://example.test/popup").unwrap();
    let (mut app, _, _) = app_with_agent_page(BrowserControl::Agent);
    let task = app.update_browser_agent(Action::PopupOpened {
        url: url.clone(),
        result: Err("over the limit".into()),
    });
    let mut opened = Vec::new();
    if let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) {
        while let Some(action) = stream.next().await {
            if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(
                Message::OpenBrowser(url),
            )) = action
            {
                opened.push(url);
            }
        }
    }
    assert_eq!(opened, [url]);
}
