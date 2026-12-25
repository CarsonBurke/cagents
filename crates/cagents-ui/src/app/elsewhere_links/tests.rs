use super::*;
use crate::{
    model::ChannelId,
    project_catalog::{History, origin::FetchUrl},
    repository::RepositoryId,
    sidebar::{ElsewhereChannel, ElsewhereComputer},
};

const HERE: &str = "b6fee368-3b3e-415a-b33b-5c271ed98ba6";
const STUDIO: &str = "5f0c7c1e-9a51-4f4e-8a3c-1b2d3e4f5a6b";
const ATTIC: &str = "0b7d1f0e-8f5c-4b51-9a4e-3f3f7d2c9a11";
const PATH: &str = "/home/user/app";

fn id(id: &str) -> DeviceId {
    id.parse().unwrap()
}

fn at(device: &str, path: &str) -> Location {
    Location {
        device: id(device),
        path: path.into(),
    }
}

fn row(target: &str, device: &str, path: &str) -> ElsewhereProject {
    ElsewhereProject {
        device: target.into(),
        computer: ElsewhereComputer {
            target: target.into(),
            device_id: Some(id(device)),
        },
        repository: path.into(),
        name: "app".into(),
        channels: vec![ElsewhereChannel {
            id: ChannelId::new(),
            title: "fix the build".into(),
            open: true,
            attention: Default::default(),
        }],
        away: None,
        link: Some(id(device)),
        joined: None,
    }
}

fn rows(rows: impl IntoIterator<Item = ElsewhereProject>) -> Vec<Arc<ElsewhereProject>> {
    rows.into_iter().map(Arc::new).collect()
}

/// A window with `app` at [`PATH`], beside a studio and an attic that have it
/// there too, as if its links had just been read.
fn window(groups: Vec<BTreeSet<Location>>) -> Cagents {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.sidebar_model
        .projects
        .push(sidebar::SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "app".into(),
            PATH.into(),
            Vec::new(),
            Vec::new(),
        ));
    app.sidebar_model.elsewhere =
        rows([row("studio", STUDIO, PATH), row("attic", ATTIC, PATH)]).into();
    app.elsewhere_links = Links {
        here: Some(id(HERE)),
        groups,
        watch: Some(FileWatch::here()),
        owed: true,
        ..Links::default()
    };
    app
}

/// What is listed together of what the person linked alone.
fn load(path: &Path) -> std::io::Result<Vec<BTreeSet<Location>>> {
    super::load(path, &[]).map(|listed| listed.groups)
}

/// A clone at [`PATH`] on `device` of the repository every other one is of.
fn clone_on(device: &str) -> Checkout {
    Checkout {
        location: at(device, PATH),
        closed: false,
        origin: FetchUrl::parse("https://github.com/acme/app").and_then(|url| url.identity(None)),
        history: History::Complete(BTreeSet::from(["1".repeat(40)])),
    }
}

fn joined(app: &Cagents) -> Vec<bool> {
    app.sidebar_model
        .elsewhere
        .iter()
        .map(|project| project.joined.is_some())
        .collect()
}

fn said(app: &Cagents) -> &str {
    &app.status.as_ref().expect("a notice").message
}

fn read(app: &mut Cagents, answers: bool, groups: Result<Vec<BTreeSet<Location>>, String>) {
    let watch = app.elsewhere_links.watch.as_ref().unwrap().id();
    drop(app.update_elsewhere_links(Event(Told::Read {
        watch,
        answers,
        armed: true,
        listed: groups.map(|groups| Listed {
            groups,
            ..Listed::default()
        }),
    })));
    app.place_linked_projects();
}

fn beside_here(device: &str, target: &str) -> Change {
    Change {
        location: at(device, PATH),
        name: "app".into(),
        device: target.into(),
        to: Wanted::With {
            partner: Partner {
                at: at(HERE, PATH),
                name: "app".into(),
            },
            place: Some("here".into()),
            listed: vec![PATH.into()],
        },
    }
}

/// studio's copy at `path`, to go with the project here while studio lists
/// `listed`.
fn moved(path: &str, listed: &[&str]) -> Change {
    let mut change = beside_here(STUDIO, "studio");
    change.location = at(STUDIO, path);
    if let Wanted::With { listed: now, .. } = &mut change.to {
        *now = listed.iter().map(Into::into).collect();
    }
    change
}

fn alone(device: &str, target: &str) -> Change {
    Change {
        to: Wanted::Alone {
            here: Some(id(HERE)),
            shown: true,
            with: None,
        },
        ..beside_here(device, target)
    }
}

/// One path on several computers is as many projects until the person says
/// otherwise, and a link is of the computer's ID, whatever goes by its name.
#[test]
fn only_linked_projects_are_listed_together() {
    let here = Some(id(HERE));
    let projects = rows([
        row("studio", STUDIO, PATH),
        row("studio", STUDIO, "/home/user/other"),
        row("attic", ATTIC, PATH),
    ]);
    assert_eq!(joins(&[], here, &projects), [None, None, None]);

    let with_here = BTreeSet::from([at(HERE, "/srv/app"), at(STUDIO, PATH)]);
    let join = ElsewhereJoin {
        here: Some("/srv/app".into()),
        first: projects[0].key(),
        shared: false,
    };
    assert_eq!(
        joins(std::slice::from_ref(&with_here), here, &projects),
        [Some(join), None, None]
    );
    // The name is another computer's now, or its ID isn't known yet.
    for link in [Some(id(ATTIC)), None] {
        let mut now = row("studio", STUDIO, PATH);
        now.link = link;
        assert_eq!(
            joins(std::slice::from_ref(&with_here), here, &rows([now])),
            [None]
        );
    }

    // Two others are listed together by themselves, under the first.
    let others = [BTreeSet::from([at(STUDIO, PATH), at(ATTIC, PATH)])];
    let join = Some(ElsewhereJoin {
        here: None,
        first: projects[0].key(),
        shared: true,
    });
    assert_eq!(joins(&others, here, &projects), [join.clone(), None, join]);
    // With one of them gone, or this computer's ID another, the one left is
    // listed by itself, and can still be separated.
    let alone = |project: &ElsewhereProject| {
        Some(ElsewhereJoin {
            here: None,
            first: project.key(),
            shared: false,
        })
    };
    assert_eq!(joins(&others, here, &projects[2..]), [alone(&projects[2])]);
    assert_eq!(
        joins(std::slice::from_ref(&with_here), None, &projects[..1]),
        [alone(&projects[0])]
    );
}

/// What the person joins and takes apart is what the next read lists, and
/// Undo leaves it as it was.
#[test]
fn undoing_a_separation_joins_the_same_projects_again() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cagents/project-locations.json");
    assert!(load(&path).unwrap().is_empty());

    assert_eq!(save(&path, &beside_here(STUDIO, "studio")), Ok(None));
    let linked = load(&path).unwrap();
    assert_eq!(linked, [BTreeSet::from([at(HERE, PATH), at(STUDIO, PATH)])]);
    // Another window that asks for the same finds it done.
    assert_eq!(save(&path, &beside_here(STUDIO, "studio")), Ok(None));
    assert_eq!(load(&path).unwrap(), linked);

    let from = save(&path, &alone(STUDIO, "studio")).unwrap().unwrap();
    assert!(from.linked);
    assert_eq!(from.partner.at, at(HERE, PATH));
    assert!(load(&path).unwrap().is_empty());
    assert_eq!(save(&path, &alone(STUDIO, "studio")), Ok(None));

    let undo = Change {
        to: Wanted::With {
            partner: from.partner,
            place: Some("here".into()),
            listed: vec![PATH.into()],
        },
        ..alone(STUDIO, "studio")
    };
    assert_eq!(save(&path, &undo), Ok(None));
    assert_eq!(load(&path).unwrap(), linked);
}

/// A computer has one copy in a project, and a copy is in one project: the
/// person is told which to list separately first.
#[test]
fn a_copy_already_shown_is_named_before_another_takes_its_place() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("project-locations.json");
    save(&path, &beside_here(STUDIO, "studio")).unwrap();
    let before = std::fs::read(&path).unwrap();

    let second = moved("/home/user/other", &[PATH, "/home/user/other"]);
    let failure = save(&path, &second).unwrap_err();
    assert_eq!(
        refusal(&second, &failure).message,
        "app already shows a copy from studio. List that one separately first."
    );
    // Nor does it give way where the list isn't of the one that joins.
    let unknown = moved("/home/user/other", &[]);
    assert_eq!(
        save(&path, &unknown),
        Err(Failure::Refused(Taken::Computer))
    );

    let mut elsewhere = beside_here(STUDIO, "studio");
    elsewhere.to = Wanted::With {
        partner: Partner {
            at: at(HERE, "/home/user/other"),
            name: "other".into(),
        },
        place: Some("here".into()),
        listed: vec![PATH.into()],
    };
    let failure = save(&path, &elsewhere).unwrap_err();
    assert_eq!(
        refusal(&elsewhere, &failure).message,
        "app on studio is already joined with another project. Separate it first."
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// The copy a project was linked with was moved on its computer, or closed
/// there. No row could separate it, so the one listed now takes its place,
/// and the old one joins nothing by itself again.
#[test]
fn a_copy_no_longer_listed_gives_way_to_the_one_that_is() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("project-locations.json");
    save(&path, &beside_here(STUDIO, "studio")).unwrap();
    save(&path, &beside_here(ATTIC, "attic")).unwrap();

    let new = "/home/user/new";
    assert_eq!(save(&path, &moved(new, &[new])), Ok(None));
    assert_eq!(
        load(&path).unwrap(),
        [BTreeSet::from([
            at(HERE, PATH),
            at(STUDIO, new),
            at(ATTIC, PATH)
        ])]
    );
    let catalog = project_catalog::load(&path).unwrap();
    assert!(
        catalog
            .claimed(&at(STUDIO, PATH))
            .is_none_or(|project| !project.spans_devices())
    );

    // Refused for another reason, it leaves the old one where it was.
    let beside_other = |path: &str| {
        let mut change = moved(path, &[path]);
        if let Wanted::With { partner, .. } = &mut change.to {
            partner.at = at(HERE, "/home/user/other");
        }
        change
    };
    save(&path, &beside_other("/home/user/older")).unwrap();
    let before = std::fs::read(&path).unwrap();
    assert_eq!(
        save(&path, &beside_other(new)),
        Err(Failure::Refused(Taken::Project))
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// A link whose other copy isn't listed is ended from the row that is, and
/// what is said of it and of its Undo claims no row that isn't there.
#[test]
fn a_copy_linked_with_nothing_listed_can_be_separated() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("project-locations.json");
    let mut others = beside_here(STUDIO, "studio");
    let Wanted::With { partner, .. } = &mut others.to else {
        unreachable!()
    };
    partner.at = at(ATTIC, PATH);
    save(&path, &others).unwrap();

    let mut app = window(load(&path).unwrap());
    app.sidebar_model.elsewhere = rows([row("studio", STUDIO, PATH)]).into();
    app.place_linked_projects();
    assert_eq!(joined(&app), [true]);
    // It can go with no other project meanwhile.
    assert_eq!(
        save(&path, &beside_here(STUDIO, "studio")),
        Err(Failure::Refused(Taken::Project))
    );
    assert!(app.separate_elsewhere(at(STUDIO, PATH)).units() > 0);

    let mut change = alone(STUDIO, "studio");
    change.to = Wanted::Alone {
        here: Some(id(HERE)),
        shown: false,
        with: None,
    };
    let from = save(&path, &change).unwrap();
    assert_eq!(from.as_ref().unwrap().partner.at, at(ATTIC, PATH));
    assert!(load(&path).unwrap().is_empty());
    drop(app.update_elsewhere_links(Event(Told::Saved(Box::new(change), Ok(from.clone())))));
    assert_eq!(
        said(&app),
        "app on studio is no longer joined with another project. cagents won’t join it again by itself."
    );
    let mut undone = others;
    undone.to = Wanted::With {
        partner: from.unwrap().partner,
        place: None,
        listed: vec![PATH.into()],
    };
    drop(app.update_elsewhere_links(Event(Told::Saved(Box::new(undone), Ok(None)))));
    assert_eq!(
        said(&app),
        "app on studio is joined with app again, which isn’t listed now."
    );
}

/// While nobody knows where the file is it can't be watched, so the next read
/// tries again.
#[test]
fn a_read_without_a_place_to_watch_leaves_that_to_the_next() {
    let directory = tempfile::tempdir().unwrap();
    let watch = FileWatch::here();
    let nowhere = Err(std::io::Error::other("no home directory"));
    let (armed, listed) = arm_and_load(nowhere, false, &watch, &[]);
    assert!(!armed && listed.is_err());
    let path = directory.path().join("project-locations.json");
    let (armed, listed) = arm_and_load(Ok(path), armed, &watch, &[]);
    assert!(armed && listed.unwrap().groups.is_empty());
    // One that was watched stays so.
    let nowhere = Err(std::io::Error::other("no home directory"));
    assert!(arm_and_load(nowhere, armed, &watch, &[]).0);
}

/// A file cagents can't read joins nothing and is left as it is, and what was
/// joined before it broke stays so.
#[test]
fn an_unreadable_catalog_joins_nothing_and_is_not_overwritten() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("project-locations.json");
    std::fs::write(&path, "{ not a catalog").unwrap();
    let error = load(&path).unwrap_err().to_string();
    for change in [beside_here(STUDIO, "studio"), alone(STUDIO, "studio")] {
        let failure = save(&path, &change).unwrap_err();
        let notice = refusal(&change, &failure);
        assert!(notice.message.ends_with("Nothing changed."), "{notice:?}");
        assert!(notice.details.is_some());
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"{ not a catalog");

    let mut app = window(Vec::new());
    read(&mut app, false, Err(error.clone()));
    assert_eq!(joined(&app), [false, false]);
    assert!(said(&app).ends_with("it shows each on its own."));
    // Once, however often the file changes.
    app.status = None;
    read(&mut app, false, Err(error.clone()));
    assert!(app.status.is_none());

    let linked = vec![BTreeSet::from([at(HERE, PATH), at(STUDIO, PATH)])];
    read(&mut app, false, Ok(linked));
    read(&mut app, false, Err(error));
    assert_eq!(joined(&app), [true, false]);
    assert!(said(&app).ends_with("it shows them as they were."));
}

/// Links another window made wait until the pointer leaves the list. One the
/// person made here shows at once.
#[test]
fn rows_under_the_pointer_move_only_for_the_person() {
    let with = |device| BTreeSet::from([at(HERE, PATH), at(device, PATH)]);
    let mut app = window(Vec::new());
    app.sidebar_state
        .hover_list(&app.sidebar_model, false, true);
    let before = sidebar::SharedRevisioned::revision(&app.sidebar_model.elsewhere);
    read(&mut app, false, Ok(vec![with(STUDIO)]));
    assert_eq!(joined(&app), [false, false]);
    assert_eq!(
        sidebar::SharedRevisioned::revision(&app.sidebar_model.elsewhere),
        before
    );
    app.sidebar_state
        .hover_list(&app.sidebar_model, false, false);
    app.place_linked_projects();
    assert_eq!(joined(&app), [true, false]);

    app.sidebar_state
        .hover_list(&app.sidebar_model, false, true);
    read(&mut app, true, Ok(vec![with(ATTIC)]));
    assert_eq!(joined(&app), [false, true]);
    // That was for the one change.
    read(&mut app, false, Ok(Vec::new()));
    assert_eq!(joined(&app), [false, true]);
}

/// A read that began before the person's change doesn't stand for it: another
/// follows, and only that one may move what is under the pointer.
#[test]
fn a_change_shows_with_the_read_that_follows_it() {
    let mut app = window(Vec::new());
    app.elsewhere_links.reading = Reading::Yes;
    drop(app.update_elsewhere_links(Event(Told::Saved(
        Box::new(beside_here(STUDIO, "studio")),
        Ok(None),
    ))));
    assert_eq!(app.elsewhere_links.reading, Reading::Outrun);
    assert!(app.elsewhere_links.answers);
    assert_eq!(
        said(&app),
        "app on studio is now shown with app here. Files and agents stay on their own computers."
    );
    read(&mut app, false, Ok(Vec::new()));
    assert_eq!(app.elsewhere_links.reading, Reading::Yes, "it reads again");
    assert!(!app.elsewhere_links.answers, "which stands for the change");
    assert!(!app.elsewhere_links.asked);
}

/// A menu drawn for a row that has gone changes nothing, rather than
/// whatever is in its place.
#[test]
fn a_stale_menu_changes_nothing() {
    let mut app = window(Vec::new());
    let gone = at(STUDIO, "/home/user/gone");
    for task in [
        app.separate_elsewhere(gone.clone()),
        app.link_elsewhere(gone, Path::new(PATH)),
        app.link_elsewhere(at(STUDIO, PATH), Path::new("/home/user/closed")),
    ] {
        assert_eq!(task.units(), 0);
    }
    assert!(said(&app).ends_with("nothing was joined or separated."));
    // Nor does one from before either computer said which it is.
    app.elsewhere_links.here = None;
    assert_eq!(
        app.link_elsewhere(at(STUDIO, PATH), Path::new(PATH))
            .units(),
        0
    );
}

/// The notice of a separation offers the way back, until it is taken or the
/// projects are joined some other way.
#[test]
fn a_separation_offers_its_undo_once() {
    let mut app = window(Vec::new());
    let separated = |app: &mut Cagents| {
        let from = Left {
            partner: Partner {
                at: at(HERE, PATH),
                name: "app".into(),
            },
            linked: true,
        };
        drop(app.update_elsewhere_links(Event(Told::Saved(
            Box::new(alone(STUDIO, "studio")),
            Ok(Some(from)),
        ))));
        assert_eq!(
            said(app),
            "app on studio has its own row again. cagents won’t join it again by itself."
        );
        assert!(app.separation_undo().is_some());
    };
    separated(&mut app);
    assert!(app.update_elsewhere_links(Event(Told::Undo)).units() > 0);
    assert!(app.separation_undo().is_none());
    assert_eq!(app.update_elsewhere_links(Event(Told::Undo)).units(), 0);

    separated(&mut app);
    drop(app.update_elsewhere_links(Event(Told::Saved(
        Box::new(beside_here(STUDIO, "studio")),
        Ok(None),
    ))));
    assert!(app.separation_undo().is_none());
}

/// With another computer's row under the keyboard, a shortcut that would
/// change this window's project says where that row is instead.
#[test]
fn a_keyboard_command_on_another_computers_row_changes_nothing_here() {
    let mut app = window(Vec::new());
    for (channel, expected) in [
        (true, "This channel is on studio. Open it to change it."),
        (
            false,
            "This project is on studio. Open one of its channels to change it.",
        ),
    ] {
        let row = ElsewhereFocus {
            device: "studio".into(),
            channel,
        };
        app.refuse_elsewhere_row(&row);
        assert_eq!(said(&app), expected);
    }
}

/// On any row of this window's, a shortcut runs with the press while other
/// computers are listed too, so what is typed next goes where it leads. On
/// another computer's, it only asks which row that is.
#[test]
fn a_shortcut_waits_only_on_another_computers_row() {
    let press = crate::app::tests::KeyPress::character("r")
        .code(keyboard::key::Code::KeyR)
        .modifiers(keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT)
        .event();
    for there in [false, true] {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.sidebar_model.elsewhere = rows([row("studio", STUDIO, PATH)]).into();
        app.settings.keyboard_shortcuts.rename_pane = vec!["Ctrl+Alt+R".into()];
        let id = if there {
            let channel = app.sidebar_model.elsewhere[0].channels[0].id;
            sidebar::elsewhere_channel_focus_id("studio", channel)
        } else {
            cosmic::widget::Id::new("sidebar.own")
        };
        press_on(&app, id, &press);
        let (task, projection) = app.answer_key(press.clone(), false, false);
        assert_eq!(app.chrome_ui.is_open(), !there);
        if there {
            assert_eq!(task.units(), 1);
            assert_eq!(projection, Projection::Unchanged);
        }
    }
}

/// Delivers `press` to a window whose keyboard is on a row called `id`.
fn press_on(app: &Cagents, id: cosmic::widget::Id, press: &keyboard::Event) {
    use cosmic::iced::advanced::widget::{Tree, operation::focusable};
    use cosmic::iced::advanced::{Layout, Shell, clipboard, layout};
    let row = cosmic::widget::button::text("Row")
        .id(id.clone())
        .on_press(());
    let mut window = crate::input_trace::observe(row, &app.input_focus.input_trace);
    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(300.0, 100.0));
    let mut tree = Tree::new(&window);
    let node = window.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, viewport.size()),
    );
    window.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut focusable::focus::<()>(id),
    );
    window.as_widget_mut().update(
        &mut tree,
        &iced::Event::Keyboard(press.clone()),
        Layout::new(&node),
        iced::mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut Vec::new()),
        &viewport,
    );
}

/// Enter in the search opens the channel it found, not the header it is under.
#[test]
fn a_search_that_finds_only_a_linked_channel_goes_to_it() {
    let mut app = window(vec![BTreeSet::from([at(HERE, PATH), at(STUDIO, PATH)])]);
    app.place_linked_projects();
    app.sidebar_state
        .apply(&SidebarAction::SearchChanged("fix the build".into()));
    let compact = app.projects_sidebar_mode() == SidebarMode::Compact;
    let own = app.sidebar_model.projects[0].id;
    assert!(sidebar::listed_for_elsewhere(
        &app.sidebar_model,
        &app.sidebar_state,
        compact,
        own
    ));
    let (computer, _) =
        sidebar::first_elsewhere_result(&app.sidebar_model, &app.sidebar_state, compact).unwrap();
    assert_eq!(computer.target, "studio");
}

/// Clones of one repository are listed together without a word from the
/// person, whose word still goes first: what they took apart stays so while
/// both match, until they undo it, and then nothing keeps the two together but
/// what they are.
#[test]
fn a_matched_project_is_separated_until_the_person_undoes_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("project-locations.json");
    let observed = [clone_on(HERE), clone_on(STUDIO)];
    let pair = BTreeSet::from([at(HERE, PATH), at(STUDIO, PATH)]);
    let listed = super::load(&path, &observed).unwrap();
    assert_eq!(listed.groups, [pair.clone()]);
    assert_eq!(listed.needed, pair);
    assert!(!path.exists(), "a match is not the person's word");

    let mut app = window(listed.groups);
    app.place_linked_projects();
    assert_eq!(joined(&app), [true, false]);
    let partner = app.partner_of(&at(STUDIO, PATH)).unwrap();
    assert_eq!(partner.at, at(HERE, PATH));
    assert!(app.separate_elsewhere(at(STUDIO, PATH)).units() > 0);
    let mut change = alone(STUDIO, "studio");
    change.to = Wanted::Alone {
        here: Some(id(HERE)),
        shown: true,
        with: Some(partner.clone()),
    };
    let left = save(&path, &change).unwrap();
    assert!(!left.as_ref().unwrap().linked);
    assert!(super::load(&path, &observed).unwrap().groups.is_empty());
    drop(app.update_elsewhere_links(Event(Told::Saved(Box::new(change.clone()), Ok(left)))));
    assert_eq!(
        said(&app),
        "app on studio has its own row again. cagents won’t join it again by itself."
    );
    assert!(app.update_elsewhere_links(Event(Told::Undo)).units() > 0);

    change.to = Wanted::Again(partner);
    assert_eq!(save(&path, &change), Ok(None));
    assert_eq!(super::load(&path, &observed).unwrap().groups, [pair]);
    assert!(load(&path).unwrap().is_empty(), "nothing was linked");
    drop(app.update_elsewhere_links(Event(Told::Saved(Box::new(change), Ok(None)))));
    assert_eq!(
        said(&app),
        "app on studio can be shown with its other copies again."
    );
}

/// Without the file nobody knows what the person took apart, so clones of one
/// repository aren't joined either, and no computer is asked.
#[test]
fn an_unreadable_catalog_matches_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("project-locations.json");
    std::fs::write(&path, "{ not a catalog").unwrap();
    assert!(super::load(&path, &[clone_on(HERE), clone_on(STUDIO)]).is_err());
}

/// A window that lists one computer reads, watches and keeps nothing for
/// links, and its list is drawn as it was; one that stops listing others lets
/// go of what it had.
#[test]
fn one_computer_asks_reads_and_watches_nothing() {
    let mut app = window(vec![BTreeSet::from([at(HERE, PATH), at(STUDIO, PATH)])]);
    app.sidebar_model.elsewhere = Vec::new().into();
    app.elsewhere_links = Links::default();
    let revision = sidebar::SharedRevisioned::revision(&app.sidebar_model.elsewhere);
    for _ in 0..3 {
        assert_eq!(app.settle_elsewhere_links().units(), 0);
        app.sync_elsewhere();
        app.sync_elsewhere_state(None);
    }
    assert!(app.elsewhere_links.watch.is_none());
    assert!(app.elsewhere_links_subscription().is_none());
    assert_eq!(app.elsewhere_links.reading, Reading::No);
    assert_eq!(app.elsewhere_links.here, None);
    assert_eq!(app.elsewhere_links.asked_for, None);
    assert!(app.elsewhere_links.origins.asked().is_empty());
    assert_eq!(
        sidebar::SharedRevisioned::revision(&app.sidebar_model.elsewhere),
        revision
    );

    let mut app = window(Vec::new());
    assert!(app.elsewhere_links_subscription().is_some());
    app.sidebar_model.elsewhere = Vec::new().into();
    assert_eq!(app.settle_elsewhere_links().units(), 0);
    assert!(app.elsewhere_links_subscription().is_none());
}
