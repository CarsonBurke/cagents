use super::*;
use crate::agent::{Activity, standing::Failure};
use crate::app::chat_ui::tests::{chat_runtime_mut, live_chat};
use crate::app::tests::context_inspector_test_app;

fn standing(app: &Cagents, card: CardId) -> Standing {
    let (_, standing) = app
        .card_agent(app.card_state(card).unwrap())
        .expect("a chat has an agent");
    standing
}

/// What the palette says beside `card`'s entry.
fn palette_says(app: &Cagents, card: CardId) -> String {
    let (_, status, _) = app
        .palette_entries()
        .into_iter()
        .find(|(_, _, message)| {
            matches!(message, Message::Palette(palette_ui::Action::FocusPane(id)) if *id == card)
        })
        .expect("the palette lists the pane");
    status
}

/// An agent that a limit, a failure or a lost connection stopped still has a
/// last report. Its channel and the palette name what stopped it, as its row
/// does, rather than calling it idle.
#[test]
fn a_stopped_agent_is_named_by_what_stopped_it() {
    let mut app = context_inspector_test_app(false);
    let card = live_chat(&mut app, Some("stopped"));
    app.sidebar_state
        .set_card_activity(card, Activity::new(Provider::Codex, ActivityState::Idle));
    assert_eq!(standing(&app, card), Standing::Idle);
    assert_eq!(palette_says(&app, card), "");

    app.sidebar_state
        .set_failures([(card, Failure::Crashed)].into());
    let member = |app: &Cagents| app.channel_member(app.card_state(card).unwrap());
    let shown = |standing| Some(sidebar::ChannelMember::Agent(Provider::Codex, standing));
    assert_eq!(
        member(&app),
        shown(Standing::Failed(Failure::Crashed)),
        "the member says what the row's mark does"
    );
    assert_eq!(palette_says(&app, card), "◌ Crashed");
    app.sidebar_state.set_failures(Default::default());

    app.sidebar_state.set_usage_waits([card].into());
    assert_eq!(member(&app), shown(Standing::Limited));
    assert_eq!(palette_says(&app, card), "◌ Out of usage");
}

/// Nothing reported is not idleness: a chat this window has no connection to
/// says so, and one never started, or whose provider ended, isn't running.
#[test]
fn a_chat_that_reported_nothing_is_not_called_idle() {
    use crate::chat::client::Wake;
    let mut app = context_inspector_test_app(false);
    let card = live_chat(&mut app, Some("lost"));
    let runtime = chat_runtime_mut(&mut app, card);
    let target = runtime.target;
    drop(app.update(Message::ChatUi(chat_ui::Action::Wake(
        target,
        Wake::Disconnected("fixture: the daemon went away".into()),
    ))));
    app.chat_loss_shows_for_test(card);
    assert!(app.chat_out_of_reach(card));
    assert_eq!(standing(&app, card), Standing::NotConnected);
    assert_eq!(
        app.channel_member(app.card_state(card).unwrap()),
        Some(sidebar::ChannelMember::Agent(
            Provider::Codex,
            Standing::NotConnected
        )),
        "its agent may be at work"
    );

    // Its provider ended, which only a connection can tell.
    let mut app = context_inspector_test_app(false);
    let card = live_chat(&mut app, Some("ended"));
    app.sidebar_state
        .set_card_activity(card, Activity::new(Provider::Codex, ActivityState::Unknown));
    assert_eq!(standing(&app, card), Standing::NotRunning);
    assert_eq!(app.channel_member(app.card_state(card).unwrap()), None);
    assert_eq!(palette_says(&app, card), "");

    // How it ended is still shown, as its row's mark does.
    app.sidebar_state
        .set_failures([(card, Failure::Crashed)].into());
    assert_eq!(
        app.channel_member(app.card_state(card).unwrap()),
        Some(sidebar::ChannelMember::Agent(
            Provider::Codex,
            Standing::Failed(Failure::Crashed)
        ))
    );
}
