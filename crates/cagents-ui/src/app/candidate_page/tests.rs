use super::super::tests::{
    open_pull_request, pull_request_cards, pull_request_test_app, ready_app_messages,
};
use super::*;
use crate::model::WorktreeId;
use crate::work::{Board, Item, ItemKey};

const HERE: &str = "/repo";
const OTHER: &str = "/other";

/// A branch the board lists, with its pull request when `pull_request` gives
/// a number and the `owner/name` it is in.
fn work(project: &str, branch: &str, pull_request: Option<(u64, &str)>) -> Item {
    serde_json::from_value(serde_json::json!({
        "project": project,
        "project_name": project.trim_start_matches('/'),
        "key": { "branch": branch },
        "branch": branch,
        "worktree": null,
        "head": null,
        "comparison": null,
        "dirty": null,
        "pull_request": pull_request.map(|(number, repository)| serde_json::json!({
            "number": number,
            "title": format!("Change {number}"),
            "url": format!("https://github.com/{repository}/pull/{number}"),
            "state": "open",
            "draft": false,
            "head_oid": "a".repeat(40),
            "contains_local_head": true,
            "checks": null,
            "review": null,
            "updated_at": "2026-01-01T00:00:00Z",
        })),
        "linear": null,
        "sessions": [],
        "last_activity": null,
        "error": null,
        "column": "in_review",
        "derived": "in_review",
        "pinned": false,
    }))
    .unwrap()
}

fn card(project: &str, branch: &str) -> CardRef {
    CardRef {
        project: project.into(),
        key: ItemKey::Branch(branch.into()),
    }
}

fn show_board(app: &mut Cagents, revision: u64, items: Vec<Item>) {
    let daemon = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("candidate-page"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("incarnation"),
    };
    let generation = app.work_ui.watch_generation();
    drop(app.update_work_ui(crate::work_ui::Action::Watched(
        generation,
        crate::work_ui::Watch::Board {
            version: crate::work_ui::BoardVersion {
                daemon: Arc::new(daemon),
                revision,
            },
            first: true,
            board: Arc::new(Board {
                generated_at_unix_ms: 1_000,
                stale_after_days: 7,
                projects: Vec::new(),
                items,
                linear_unavailable: None,
            }),
        },
    )));
}

/// Two projects' work: #7 and #8 here, #7 elsewhere, and a branch without a
/// pull request.
fn board() -> Vec<Item> {
    vec![
        work(HERE, "seven", Some((7, "o/r"))),
        work(HERE, "eight", Some((8, "o/r"))),
        work(HERE, "later", None),
        work(OTHER, "seven", Some((7, "o/other"))),
    ]
}

/// A window on the list, `width` wide, with the keyboard in it.
fn listing(width: f32) -> (Cagents, CardId) {
    let (mut app, _) = pull_request_test_app(&[7, 8]);
    let other = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        other,
        RepositoryId::new(),
        "other".into(),
        OTHER.into(),
        vec![SidebarWorktree::from_durable(
            WorktreeId::new(),
            OTHER.into(),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    app.repository_load.github_availability.insert(
        other,
        GitHubAvailability::Ready {
            repository_key: GitHubRepoKey::new("github.com", None, "o", "other").unwrap(),
            pull_requests: Vec::new(),
            read: None,
        },
    );
    app.workspace.resize_viewport(width);
    drop(app.open_utility_card(CardKind::Work));
    let list = app.utility_card(&CardKind::Work).expect("the list is open");
    show_board(&mut app, 1, board());
    (app, list)
}

/// A window on the list as someone goes through it, on the first of its rows,
/// with the page beside it. Gives the list and the page.
pub(in crate::app) fn going_through_the_list() -> (Cagents, CardId, CardId) {
    use crate::candidates_ui::{Action, Listed};
    let (mut app, list) = listing(1600.0);
    app.settings.candidates_enabled = true;
    drop(app.update_work_ui(crate::work_ui::Action::Layout(
        crate::work_ui::Layout::Candidates,
    )));
    drop(app.candidates_shown());
    let ticket = app
        .candidates_ui
        .reading_ticket()
        .expect("the list is being read");
    let listed = Listed::new(Vec::new(), Vec::new(), None);
    drop(app.update_candidates_ui(Action::Listed(ticket, Ok(Some(listed)))));
    drop(app.update_candidates_ui(Action::Old(true)));
    drop(app.update_candidates_ui(Action::Step(isize::MIN)));
    let page = app.list_page().expect("the row is on the page");
    (app, list, page)
}

/// A window on the list, and a pull request it lists.
pub(in crate::app) fn listed_pull_request() -> (Cagents, CardRef) {
    (listing(1600.0).0, card(HERE, "seven"))
}

fn page(app: &Cagents) -> CardId {
    let pages = pull_request_cards(app);
    assert_eq!(pages.len(), 1, "one page serves every card");
    pages[0].0
}

fn pane(app: &Cagents) -> &PullRequestPane {
    match app.cards.get(&page(app)) {
        Some(CardRuntime::PullRequests(pane)) => pane,
        _ => panic!("the page is a pull request pane"),
    }
}

fn keyboard_stays_in(app: &Cagents, list: CardId) {
    assert_eq!(app.workspace.focused(), Some(list));
    assert_eq!(app.durable.focused, Some(list));
}

/// Going down the list turns the one pane beside it, which neither the
/// keyboard nor the active pane goes to.
#[test]
fn moving_down_the_list_turns_the_page_beside_it() {
    let (mut app, list) = listing(1600.0);
    assert_eq!(app.shown_candidate(), None);

    drop(app.show_candidate(card(HERE, "seven"), false));
    let opened = page(&app);
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        [list, opened],
        "it opens directly after the list"
    );
    assert!(pane(&app).review.answers_for(7));
    assert_eq!(app.shown_candidate(), Some(&card(HERE, "seven")));
    keyboard_stays_in(&app, list);

    drop(app.show_candidate(card(HERE, "eight"), false));
    assert_eq!(page(&app), opened);
    assert!(pane(&app).review.answers_for(8));
    assert_eq!(app.shown_candidate(), Some(&card(HERE, "eight")));
    keyboard_stays_in(&app, list);
}

/// A card of another project turns the same pane to that project's
/// repository, though both have a #7.
#[test]
fn a_card_of_another_project_turns_the_same_page() {
    let (mut app, list) = listing(1600.0);
    drop(app.show_candidate(card(HERE, "seven"), false));
    let opened = page(&app);

    drop(app.show_candidate(card(OTHER, "seven"), false));
    assert_eq!(page(&app), opened);
    assert_eq!(pane(&app).repository, Path::new(OTHER));
    let source = pane(&app).review.source().expect("it reads the other one");
    assert_eq!(source.repository.name, "other");
    assert_eq!(source.worktree, Path::new(OTHER));
    assert!(pane(&app).review.answers_for(7));
    assert!(app.durable.cards.iter().any(|card| matches!(
        &card.kind,
        CardKind::PullRequests(view) if view.repository == Path::new(OTHER)
    )));
    assert_eq!(app.shown_candidate(), Some(&card(OTHER, "seven")));
    keyboard_stays_in(&app, list);
}

/// Work without a pull request says so rather than leaving the previous one
/// on the page, and the page opens it once it has one.
#[test]
fn a_branch_without_a_pull_request_says_so_until_it_has_one() {
    let (mut app, _) = listing(1600.0);
    drop(app.show_candidate(card(HERE, "seven"), false));
    drop(app.show_candidate(card(HERE, "later"), false));
    assert!(!pane(&app).review.is_open());
    let note = pane(&app).note.as_ref().expect("the page says why");
    assert_eq!(note.title, "later");
    assert_eq!(note.link, None);
    assert_eq!(app.shown_candidate(), Some(&card(HERE, "later")));

    let mut items = board();
    items[2] = work(HERE, "later", Some((8, "o/r")));
    show_board(&mut app, 2, items);
    drop(app.show_candidate(card(HERE, "later"), false));
    assert_eq!(pane(&app).note, None);
    assert!(pane(&app).review.answers_for(8));
}

/// A pull request this window can't read says where it is instead of
/// showing another repository's pull request of the same number.
#[test]
fn a_pull_request_this_window_cant_read_says_so_and_links_to_it() {
    let (mut app, _) = listing(1600.0);
    let away = app.sidebar_model.projects[1].id;
    let device =
        crate::device::DeviceKey::Device(uuid::Uuid::new_v4().to_string().parse().unwrap());
    app.project_devices.assign(away, device);
    let mut items = board();
    items.push(work("/closed", "seven", Some((7, "o/closed"))));
    items.push(work(HERE, "fork", Some((7, "fork/r"))));
    show_board(&mut app, 2, items);

    for (candidate, says, link) in [
        (
            card("/closed", "seven"),
            "Open closed in this window",
            "https://github.com/o/closed/pull/7",
        ),
        (
            card(OTHER, "seven"),
            "another computer",
            "https://github.com/o/other/pull/7",
        ),
        (
            card(HERE, "fork"),
            "It is in fork/r",
            "https://github.com/fork/r/pull/7",
        ),
    ] {
        drop(app.show_candidate(candidate.clone(), false));
        let note = pane(&app).note.as_ref().expect("the page says why");
        assert!(note.detail.contains(says), "{}", note.detail);
        assert_eq!(note.link.as_ref().map(Url::as_str), Some(link));
        assert!(!pane(&app).review.is_open());
        assert_eq!(app.shown_candidate(), Some(&candidate));
    }
}

/// The list may name a card that has just gone, and ask twice for one.
#[test]
fn a_card_that_is_gone_or_already_shown_changes_nothing() {
    let (mut app, _) = listing(1600.0);
    drop(app.show_candidate(card(HERE, "gone"), false));
    assert!(pull_request_cards(&app).is_empty());

    drop(app.show_candidate(card(HERE, "seven"), false));
    let durable = Arc::clone(&app.durable);
    let camera = app.workspace.camera();
    drop(app.show_candidate(card(HERE, "gone"), false));
    drop(app.show_candidate(card(HERE, "seven"), false));
    assert_eq!(app.shown_candidate(), Some(&card(HERE, "seven")));
    assert!(Arc::ptr_eq(&durable, &app.durable));
    assert_eq!(app.workspace.camera(), camera);
}

fn shown_in(app: &Cagents, card: CardId, number: u64) -> bool {
    matches!(app.cards.get(&card), Some(CardRuntime::PullRequests(pane))
        if pane.review.answers_for(number))
}

/// A pull request opened from elsewhere gets a pane of its own, which the
/// list never turns, unless the page already shows it.
#[test]
fn a_pull_request_opened_from_elsewhere_leaves_the_page_alone() {
    let (mut app, list) = listing(1600.0);
    let project = app.sidebar_model.projects[0].id;
    drop(app.show_candidate(card(HERE, "seven"), false));
    let page = page(&app);
    drop(app.update(open_pull_request(project, 7)));
    assert_eq!(pull_request_cards(&app).len(), 1);

    drop(app.update(open_pull_request(project, 8)));
    let opened = pull_request_cards(&app)
        .into_iter()
        .map(|(card, _)| card)
        .find(|card| *card != page)
        .expect("it has a pane of its own");
    assert!(shown_in(&app, opened, 8));
    assert_eq!(app.shown_candidate(), Some(&card(HERE, "seven")));
    // The page keeps its place beside the list, so that the arrows turn what
    // the person sees.
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        [list, page, opened]
    );

    drop(app.show_candidate(card(OTHER, "seven"), false));
    drop(app.show_candidate(card(HERE, "seven"), false));
    assert!(shown_in(&app, page, 7));
    assert!(shown_in(&app, opened, 8));
    assert_eq!(pull_request_cards(&app).len(), 2);
}

/// Another pull request opened in the page itself makes the pane the
/// person's: the list goes on in a page of its own and leaves that one be.
#[test]
fn a_page_taken_for_another_pull_request_is_kept() {
    let (mut app, list) = listing(1600.0);
    drop(app.show_candidate(card(HERE, "seven"), false));
    let taken = page(&app);
    drop(app.update(Message::PullRequestReview {
        card: taken,
        action: Action::OpenNumber(8),
    }));
    assert_eq!(app.shown_candidate(), None);

    drop(app.show_candidate(card(OTHER, "seven"), false));
    drop(app.show_candidate(card(HERE, "seven"), false));
    assert!(shown_in(&app, taken, 8));
    let page = app.list_page().expect("the list has a page");
    assert_ne!(page, taken);
    assert!(shown_in(&app, page, 7));
    assert_eq!(pull_request_cards(&app).len(), 2);
    assert_eq!(
        app.workspace.order().take(2).collect::<Vec<_>>(),
        [list, page]
    );
}

/// The list turns the same pane after a restart, but not one the person has
/// opened something else in since.
#[test]
fn the_list_has_the_same_page_after_a_restart() {
    let restarted = |app: &mut Cagents| {
        let saved = serde_json::to_string(&app.capture_window_view()).unwrap();
        app.candidate_pages = serde_json::from_str::<WindowView>(&saved)
            .unwrap()
            .candidate_pages;
        assert_eq!(app.shown_candidate(), None);
    };
    let (mut app, _) = listing(1600.0);
    drop(app.show_candidate(card(HERE, "seven"), false));
    let opened = page(&app);
    restarted(&mut app);
    drop(app.show_candidate(card(HERE, "eight"), false));
    assert_eq!(page(&app), opened);

    drop(app.update(Message::PullRequestReview {
        card: opened,
        action: Action::OpenNumber(7),
    }));
    restarted(&mut app);
    drop(app.show_candidate(card(HERE, "eight"), false));
    assert!(shown_in(&app, opened, 7));
    assert_eq!(pull_request_cards(&app).len(), 2);
}

/// The list goes wherever it is asked for, and its page is filed where it was
/// opened. Coming back to a strip turns the page that strip has.
#[test]
fn the_list_has_one_page_in_each_strip_it_is_used_in() {
    let (mut app, _) = listing(1600.0);
    let show = |app: &mut Cagents, strip: &str, number: u64, branch: &str| {
        drop(app.show_worktree(strip.into(), false, DurableChange::Navigation));
        drop(app.open_utility_card(CardKind::Work));
        drop(app.show_candidate(card(HERE, branch), false));
        let page = app.list_page().expect("the list has a page");
        assert!(shown_in(app, page, number));
        page
    };
    let here = show(&mut app, HERE, 7, "seven");
    let other = show(&mut app, OTHER, 8, "eight");
    assert_ne!(here, other);
    assert!(shown_in(&app, here, 7));
    assert_eq!(show(&mut app, HERE, 8, "eight"), here);
    assert_eq!(show(&mut app, OTHER, 7, "seven"), other);
    assert_eq!(pull_request_cards(&app).len(), 2);
}

/// Coming back to a strip that has its page, the list goes directly before
/// it, wherever the keyboard was, so that its rows turn what is in view.
#[test]
fn the_list_comes_back_to_the_page_it_left() {
    let (mut app, list) = listing(1600.0);
    let project = app.sidebar_model.projects[0].id;
    drop(app.show_candidate(card(HERE, "seven"), false));
    let left = page(&app);
    drop(app.update(open_pull_request(project, 8)));
    let far = app.workspace.order().last().unwrap();
    assert_ne!(far, left);
    drop(app.update(Message::CloseCard(list)));
    drop(app.update(Message::CommitClose(list)));
    drop(app.update(Message::FocusCard(far)));

    drop(app.open_utility_card(CardKind::Work));
    let list = app.utility_card(&CardKind::Work).unwrap();
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), [list, left, far]);
    assert_eq!(app.list_page(), Some(left));
}

/// The list is of this computer's work wherever it is open: its page keeps
/// the pull request it is on when it is filed in another computer's channel,
/// though that one has a project at the same path.
#[test]
fn a_list_in_another_computers_channel_reads_this_computers_pull_requests() {
    use super::super::device_keys::{away, place_card_on};
    let (mut app, list) = listing(1600.0);
    let here = app.sidebar_model.projects[0].id;
    let there = ProjectId::new();
    app.sidebar_model.projects.insert(
        0,
        SidebarProject::new(
            there,
            RepositoryId::new(),
            "project".into(),
            HERE.into(),
            Vec::new(),
            Vec::new(),
        ),
    );
    app.project_devices.assign(there, away());
    place_card_on(&mut app, list, away());
    let channel = app
        .durable
        .channels
        .iter()
        .find(|channel| channel.cards.contains(&list))
        .unwrap()
        .id;
    Arc::make_mut(&mut app.durable).active_channel = Some(channel);

    drop(app.show_candidate(card(HERE, "seven"), false));
    let page = page(&app);
    assert_eq!(app.card_elsewhere_device(page), Some(away()));
    let read = |app: &mut Cagents| {
        assert_eq!(app.pull_request_project(page), Some(here));
        drop(app.open_pending_pull_requests(here));
        drop(app.open_pending_pull_requests(there));
        assert!(pane(app).review.is_open());
        assert!(pane(app).review.source().is_some());
    };
    read(&mut app);
    assert_eq!(app.shown_candidate(), Some(&card(HERE, "seven")));

    // Taken for another pull request, or with the list closed, the pane is
    // still about this computer's.
    drop(app.update(Message::PullRequestReview {
        card: page,
        action: Action::OpenNumber(8),
    }));
    read(&mut app);
    drop(app.update(Message::CloseCard(list)));
    drop(app.update(Message::CommitClose(list)));
    assert_eq!(app.utility_card(&CardKind::Work), None);
    read(&mut app);
}

/// Work the page had no pull request for shows the one it gets, without
/// another press.
#[test]
fn a_page_without_a_pull_request_shows_the_one_opened_since() {
    let (mut app, list) = listing(1600.0);
    drop(app.show_candidate(card(HERE, "later"), false));
    assert!(pane(&app).note.is_some());
    show_board(&mut app, 2, board());
    assert!(pane(&app).note.is_some());

    let mut items = board();
    items[2] = work(HERE, "later", Some((8, "o/r")));
    show_board(&mut app, 3, items);
    assert_eq!(pane(&app).note, None);
    assert!(pane(&app).review.answers_for(8));
    assert_eq!(app.shown_candidate(), Some(&card(HERE, "later")));
    keyboard_stays_in(&app, list);
}

/// The workspace's slots hold the page too: it takes one where there is
/// room, comes back to one after leaving, and never adds one too many.
#[test]
fn the_page_takes_a_slot_of_the_workspace_while_one_is_free() {
    let (mut app, list) = listing(1600.0);
    app.settings
        .set_experiment(crate::settings::Experiment::WorkspaceView, true);
    app.settings.panes_side_by_side = 1;
    drop(app.update(Message::Slots(slots::Action::Toggle)));
    assert_eq!(app.slots_ui.slots.cards(), [list]);
    app.notices.clear();

    drop(app.show_candidate(card(HERE, "seven"), false));
    assert!(pull_request_cards(&app).is_empty());
    assert!(app.status.is_some() || app.notices.recent().next().is_some());

    app.settings.panes_side_by_side = 2;
    drop(app.show_candidate(card(HERE, "seven"), false));
    let opened = page(&app);
    assert_eq!(app.slots_ui.slots.cards(), [list, opened]);

    drop(app.update(Message::Slots(slots::Action::Remove(opened))));
    assert_eq!(app.slots_ui.slots.cards(), [list]);
    drop(app.show_candidate(card(HERE, "eight"), false));
    assert_eq!(page(&app), opened);
    assert_eq!(app.slots_ui.slots.cards(), [list, opened]);
    assert!(pane(&app).review.answers_for(8));
}

/// With every slot of the workspace taken the arrows have no page to turn,
/// and going into a pull request opens it in the marked slot.
#[test]
fn entering_a_pull_request_with_every_slot_taken_opens_it_in_the_marked_one() {
    let (mut app, list) = listing(1600.0);
    app.settings
        .set_experiment(crate::settings::Experiment::WorkspaceView, true);
    app.settings.panes_side_by_side = 1;
    drop(app.update(Message::Slots(slots::Action::Toggle)));
    assert_eq!(app.slots_ui.slots.cards(), [list]);

    let entered = ready_app_messages(app.show_candidate(card(HERE, "seven"), true));
    let opened = page(&app);
    assert!(shown_in(&app, opened, 7));
    for message in entered {
        if matches!(message, Message::FocusCard(_)) {
            drop(app.update(message));
        }
    }
    assert_eq!(app.slots_ui.slots.cards(), [opened]);
    assert_eq!(app.workspace.focused(), Some(opened));
}

/// A review with something still on its way stays, and the window says why.
#[test]
fn a_review_that_cant_be_left_stays_and_says_why() {
    let (mut app, _) = listing(1600.0);
    drop(app.show_candidate(card(HERE, "seven"), false));
    let opened = page(&app);
    let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&opened) else {
        unreachable!()
    };
    pane.review.fixture_existing_checkout_pending();

    for next in [card(HERE, "eight"), card(OTHER, "seven")] {
        app.status = None;
        drop(app.show_candidate(next, false));
        assert_eq!(app.shown_candidate(), Some(&card(HERE, "seven")));
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.contains("Wait for the checkout"))
        );
    }
}

/// The list and its page share a window with room for both; in a narrower
/// one each keeps its width.
#[test]
fn the_list_and_its_page_share_a_window_with_room_for_both() {
    let widths = |app: &Cagents, list| {
        [list, page(app)].map(|card| app.card_state(card).unwrap().width_fraction)
    };
    let (mut app, list) = listing(1600.0);
    app.card_state_mut(list).unwrap().width_fraction = 1.0;
    drop(app.workspace.set_card_width(list, CardWidth::Fraction(1.0)));
    drop(app.show_candidate(card(HERE, "seven"), false));
    let [listed, shown] = widths(&app, list);
    assert_eq!(listed, shown);
    assert!(listed + shown <= 1.0, "{listed} and {shown}");
    keyboard_stays_in(&app, list);

    let (mut app, list) = listing(900.0);
    app.card_state_mut(list).unwrap().width_fraction = 1.0;
    drop(app.workspace.set_card_width(list, CardWidth::Fraction(1.0)));
    drop(app.show_candidate(card(HERE, "seven"), false));
    assert_eq!(widths(&app, list)[0], 1.0);
    keyboard_stays_in(&app, list);
}

/// Pressing Enter on the card that is shown goes to its page.
#[test]
fn entering_the_shown_card_goes_to_its_page() {
    let (mut app, list) = listing(1600.0);
    drop(app.show_candidate(card(HERE, "seven"), false));
    keyboard_stays_in(&app, list);
    let opened = page(&app);
    let task = app.show_candidate(card(HERE, "seven"), true);
    let messages = ready_app_messages(task);
    assert!(
        matches!(messages.as_slice(), [Message::FocusCard(card)] if *card == opened),
        "{} messages",
        messages.len()
    );
}
