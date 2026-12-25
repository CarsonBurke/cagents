//! News read in another window or on a phone, which the journal says of its
//! notice, is read in this window too.
use super::*;
use crate::{
    notifications::{Kind, Notice},
    sidebar::{SelectionRow, SidebarFilter},
};

/// An app with one pane nobody looks at, and its session.
fn window() -> (Cagents, CardId, TerminalId) {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    app.refresh_ui.focused = false;
    let card = app.durable.cards[0].id;
    let session = card_session(&app.durable.cards[0]).unwrap();
    (app, card, session)
}

fn news(session: TerminalId, kind: Kind) -> Notice {
    let mut notice = attention_snapshot(session).notices.remove(0);
    notice.event.evidence.kind = kind;
    notice
}

fn read(notice: &Notice) -> Notice {
    Notice {
        acknowledged: true,
        ..notice.clone()
    }
}

fn tell(app: &mut Cagents, notices: &[Notice]) {
    drop(app.update_notifications(Action::Snapshot(Snapshot {
        notices: notices.to_vec(),
        diagnostic: None,
    })));
}

/// A window that told the journal of a read it only heard about would have
/// every window answer every read.
fn says_nothing_back(app: &Cagents) {
    assert!(
        app.notification_ui
            .pending
            .lock()
            .unwrap()
            .acknowledged
            .is_empty()
    );
}

#[test]
fn news_read_elsewhere_is_read_here() {
    for kind in [Kind::Succeeded, Kind::Waiting, Kind::Failed] {
        let (mut app, card, session) = window();
        let notice = news(session, kind);
        tell(&mut app, std::slice::from_ref(&notice));
        assert!(app.sidebar_state.has_card_update(card), "{kind:?}");
        tell(&mut app, &[read(&notice)]);
        assert!(!app.sidebar_state.has_card_update(card), "{kind:?}");
        let attention = app.sidebar_state.card_attention(card);
        assert_eq!((attention.unread, attention.failed), (0, 0), "{kind:?}");
        says_nothing_back(&app);
    }
}

/// The journal repeats a read notice until newer news takes its place, and a
/// window may hear that an agent finished before the journal says so.
#[test]
fn a_read_takes_no_later_news_with_it() {
    let (mut app, card, session) = window();
    let notice = news(session, Kind::Succeeded);
    tell(&mut app, std::slice::from_ref(&notice));
    tell(&mut app, &[read(&notice)]);
    assert!(!app.sidebar_state.has_card_update(card));
    app.sidebar_state.observe_card_update(card);
    tell(&mut app, &[read(&notice)]);
    app.reproject_notification_unread();
    assert!(app.sidebar_state.has_card_update(card));
}

/// News in place of what was read is unread.
#[test]
fn news_in_place_of_a_read_marks_the_card() {
    let (mut app, card, session) = window();
    let notice = news(session, Kind::Succeeded);
    tell(&mut app, std::slice::from_ref(&notice));
    tell(&mut app, &[read(&notice)]);
    assert!(!app.sidebar_state.has_card_update(card));
    tell(&mut app, &[news(session, Kind::Succeeded)]);
    assert!(app.sidebar_state.has_card_update(card));
}

#[test]
fn the_echo_of_a_read_here_takes_no_later_news_with_it() {
    let (mut app, card, session) = window();
    let notice = news(session, Kind::Succeeded);
    tell(&mut app, std::slice::from_ref(&notice));
    drop(app.mark_cards_read(vec![card]));
    assert!(!app.sidebar_state.has_card_update(card));
    app.sidebar_state.observe_card_update(card);
    tell(&mut app, &[read(&notice)]);
    assert!(app.sidebar_state.has_card_update(card));
}

/// Which news a restored mark stands for is not saved, and the journal keeps
/// reads long after they were made.
#[test]
fn a_restored_mark_outlasts_reads_from_before_the_window_opened() {
    let (mut app, card, session) = window();
    app.sidebar_state
        .restore_unread_updates(BTreeMap::from([(card, None)]));
    let old = read(&news(session, Kind::Succeeded));
    // The daemon says nothing until it has its journal, at a start of its own
    // as well as of the window.
    for _ in 0..2 {
        tell(&mut app, &[]);
        assert!(app.sidebar_state.has_card_update(card));
        tell(&mut app, std::slice::from_ref(&old));
        assert!(app.sidebar_state.has_card_update(card));
    }
    says_nothing_back(&app);
}

/// A window in front reads the news as it comes, so another may first hear
/// of the notice once it is read.
#[test]
fn news_first_heard_of_as_read_is_read_here() {
    let (mut app, card, session) = window();
    tell(&mut app, &[read(&news(session, Kind::Succeeded))]);
    app.sidebar_state.observe_card_update(card);
    tell(&mut app, &[read(&news(session, Kind::Succeeded))]);
    assert!(!app.sidebar_state.has_card_update(card));
    says_nothing_back(&app);
}

/// One session in two panes nobody manages belongs to neither. It is settled
/// once there is one again, without another word from the journal.
#[test]
fn a_read_waits_for_the_pane_it_belongs_to() {
    let (mut app, card, session) = window();
    let notice = news(session, Kind::Succeeded);
    tell(&mut app, std::slice::from_ref(&notice));
    let mut alias = app.durable.cards[0].clone();
    alias.id = CardId::new();
    let alias_id = alias.id;
    Arc::make_mut(&mut app.durable).cards.push(alias);
    tell(&mut app, &[read(&notice)]);
    assert!(app.sidebar_state.has_card_update(card));

    Arc::make_mut(&mut app.durable)
        .cards
        .retain(|known| known.id != alias_id);
    app.reproject_notification_unread();
    assert!(!app.sidebar_state.has_card_update(card));
}

/// The Attention list keeps the row of a failure read elsewhere where it
/// was, as it does for one read here.
#[test]
fn attention_keeps_the_row_of_a_failure_read_elsewhere() {
    let (mut app, card, session) = window();
    let (project, channel) = (ProjectId::new(), ChannelId::new());
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            id: channel,
            project_id: project,
            title: "channel".into(),
            title_source: Default::default(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
    drop(app.update(Message::Sidebar(SidebarAction::SetFilter(
        SidebarFilter::Attention,
    ))));
    let row = SelectionRow::Channel(channel);
    let notice = news(session, Kind::Failed);
    tell(&mut app, std::slice::from_ref(&notice));
    assert!(app.visible_sidebar_rows().contains(&row));
    tell(&mut app, &[read(&notice)]);
    assert_eq!(app.sidebar_state.card_attention(card).failed, 0);
    assert!(app.visible_sidebar_rows().contains(&row));
}
